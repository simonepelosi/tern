//! Hosts in the window ([`crate::session::hosts`]):
//!
//! - **The host button** beside the session button in the tab bar, shown while
//!   the current session runs on a remote host: its connection dot and name. A
//!   press opens the host popover.
//! - **The host popover**: the connection (live, reconnecting, failed with
//!   Retry), the identity chain `tern whoami` prints there (who you are, how
//!   you proved it, from where, acting as which user), and the host's actions
//!   with their keycaps: new session there, switch host, disconnect; and who
//!   else is attached there from another machine (presence), each with its
//!   identity chain and since when (windows and scripts on the host itself are
//!   left out: they are its own user's). This machine's popover leaves out its
//!   name, who acts there and New session while every session runs here
//!   ([`Session::named`](crate::session::Session::named)).
//! - **The peer stack** at the end of the tab bar: the initials of clients
//!   attached to the current session's host from other machines, then the
//!   signed-in Stencil account's picture or initial ([`account::signed_in_as`],
//!   [`super::picture`]); shown while either is there. Rail's column gives it a
//!   row of its own, where the account's name follows its picture. A press
//!   opens the host popover, which leads with the account (Go to Stencil,
//!   Settings…, Sign out) while signed in.
//! - **Add remote host** (⌃⌘N): a dialog taking an address, an endpoint id
//!   (reached through the relay) or a peer found on the tailnet
//!   ([`remote::discover`](crate::daemon::remote::discover)), and the user to
//!   act as. The first connection stops on the host key's fingerprint for the
//!   user to compare and trust (the pin is kept; a changed key later is
//!   refused); an endpoint id is the key, so it connects straight away. Once
//!   attached the dialog closes on the host's sessions (offering the host's
//!   running windows when it kept none for this one:
//!   [`super::picker::offer_host_windows`]). Hosts in `~/.ssh/config` not added
//!   yet are listed too: one of them, or a host a plain connect could not reach
//!   or log in to, is set up over SSH in place (`setup`: Tern installed, its
//!   service started, the key pinned).
//! - **The palette's Hosts scope** ([`Pick`]): Switch host (⌃⌘H; choosing a
//!   disconnected saved host connects it, while hosts in the window offer
//!   Disconnect), New session on host, Disconnect from host, Forget saved host
//!   (asks before forgetting a disconnected host), and Update remote host
//!   (those running an older Tern: `update`).
//!
//! Connection states read calmly: a steady `--accent` dot while connected,
//! a slow shimmer while reconnecting, a `--bad` dot with Retry once it gave
//! up.

use std::{borrow::Cow, mem};

#[cfg(native)]
use flume::Receiver;
use stencil_i18n::tr;
use stencil_kit::{FieldAction, Kbd, Kbds};
use stencil_ui::{Document, Event, Key, NodeId, Tag, sheet, ui};
use tern_icons::Icon;

#[cfg(native)]
use super::services::Capability;
use super::{
	Tern, account,
	commands::Command,
	palette,
	picture::Picture,
	reactive::{self, Change, Phase, Reaction},
	sessions, tabbar,
};
use crate::session::hosts::{self, Host, HostId, HostRef, HostState};

pub(in crate::view) const HOSTS: stencil_ui::Sheet = sheet!("../../styles/hosts.css");

#[cfg(desktop)]
mod setup;
#[cfg(desktop)]
pub mod update;

/// Whether this build sets machines up over SSH (not in a browser tab or
/// on iOS, which have no ssh to run).
const SETUP: bool = cfg!(desktop);

/// Gap between the popover and the viewport edge (px).
const EDGE: f32 = 8.0;

/// What choosing a host in the palette's Hosts scope does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pick {
	/// Show its sessions, connecting first if needed (Switch host).
	#[default]
	Switch,
	/// Open a new session there.
	NewSession,
	/// Disconnect from it (remote hosts only).
	Disconnect,
	/// Forget it: a saved host that is not connected ([`Hosts::saved`]).
	Forget,
	/// Update its Tern (remote hosts running an older one).
	Update,
}

impl Pick {
	/// The palette group its rows list under.
	pub const fn group(self) -> &'static str {
		match self {
			Self::Switch => "Hosts",
			Self::NewSession => "New session on",
			Self::Disconnect => "Disconnect from",
			Self::Forget => "Forget",
			Self::Update => "Update",
		}
	}

	/// Whether host `host` is one to pick.
	#[cfg_attr(
		not(desktop),
		expect(clippy::missing_const_for_fn, reason = "the desktop asks for a host's update")
	)]
	pub fn lists(self, app: &Tern, host: &Host) -> bool {
		match self {
			Self::Switch | Self::NewSession => true,
			Self::Disconnect => !host.is_local(),
			// Its rows are the saved hosts, none of them in the window.
			Self::Forget => false,
			#[cfg(desktop)]
			Self::Update => update::offered(app, host.id).is_some(),
			#[cfg(not(desktop))]
			Self::Update => {
				let _ = app;
				false
			},
		}
	}
}

/// A peer the dialog offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
	/// Its name.
	pub name:    String,
	/// Its address (`host:port`).
	pub address: String,
	/// Where it was found (`tailnet · macOS · can@github`, `configured`).
	pub detail:  String,
}

/// What the dialog's discovery worker finds, as it finds it.
#[cfg(native)]
enum Found {
	/// The hosts in `~/.ssh/config` (quick: sent first).
	Ssh(Vec<String>),
	/// The Tern hosts on the tailnet (the last news).
	Peers(Vec<Peer>),
}

/// What the dialog's primary button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Primary {
	/// Connect to the host typed.
	Connect,
	/// Set up the host picked from `~/.ssh/config`.
	SetUp,
	/// Set up the host a plain connect could not reach or log in to.
	SetUpInstead,
}

impl Primary {
	/// Its button's words.
	const fn label(self) -> &'static str {
		match self {
			Self::Connect => "Connect",
			Self::SetUp => "Set up",
			Self::SetUpInstead => "Set up over SSH",
		}
	}
}

/// Add remote host. The wizard owns the live host input; its
/// suggestions can also be requested before it opens by the phone's Hosts page.
#[derive(Default)]
struct Dialog {
	open:     bool,
	card:     NodeId,
	host:     NodeId,
	pending:  Option<HostRef>,
	/// Whether `pending` is this dialog's to give up when it connects to
	/// another address: the dialog put it in the window, or its setup saved it.
	#[cfg(native)]
	ours:     bool,
	/// The host a finished setup saved that was not saved before.
	#[cfg(desktop)]
	added:    Option<HostRef>,
	/// The host the dialog failed to connect to and sets up instead: setup
	/// may save the machine under another spec, which then replaces it.
	#[cfg(desktop)]
	replaces: Option<crate::daemon::remote::HostSpec>,
	error:    Option<String>,
	found:    Vec<Peer>,
	ssh:      Vec<String>,
	/// A picked SSH alias takes precedence while the input still names it.
	ssh_pick: Option<String>,
	#[cfg(native)]
	discover: Option<Receiver<Found>>,
	#[cfg(native)]
	looked:   bool,
	#[cfg(desktop)]
	setup:    Option<setup::Run>,
	handle:   Option<stencil_kit::DialogHandle>,
	sheet:    Option<Sheet>,
}

/// The phone sheet has a separate action slot. Keep the approved fingerprint
/// visible until the connection it started succeeds or fails.
struct Sheet {
	foot:     NodeId,
	trusting: Option<String>,
}

/// The open host/account popover and where it opened from.
#[derive(Clone, Copy)]
struct HostPopover {
	/// Its backdrop (`.tn-hp-back`), holding `.tn-hp` as its only child.
	back:    NodeId,
	/// The host it describes.
	host:    HostId,
	/// The control that opened it (`.tn-peers` or `.tn-host-tab`), when one did.
	invoker: Option<NodeId>,
	/// Fallback viewport top-left when not seated on the dock.
	at:      (f32, f32),
}

/// The host button, popover and dialog.
#[derive(Default)]
pub struct Hosts {
	/// The open popover.
	popover:   Option<HostPopover>,
	/// What held focus when the popover opened (it gets it back on close).
	prev:      Option<NodeId>,
	/// The dialog.
	dialog:    Dialog,
	/// What the palette's Hosts scope does.
	pub pick:  Pick,
	/// The disconnected saved hosts offered when switching or forgetting, as
	/// the palette lists them: its rows index them, so only listing replaces
	/// them ([`sync_saved`]).
	pub saved: Vec<crate::daemon::remote::SavedHost>,
	/// The addresses of the window's hosts [`Self::saved`] was read beside;
	/// `None` reads it anew.
	beside:    Option<Vec<String>>,
	/// Updates of remote hosts under way.
	#[cfg(desktop)]
	updates:   update::Updates,
}

/// The note shown when a host's Tern predates a feature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TooOld {
	/// The headline: who runs an older Tern.
	pub title:  String,
	/// What to do about it, and what it gets you.
	pub detail: String,
}

/// The too-old note for host `name`, updating which lets the user `to`
/// (a phrase such as "see its processes here").
pub fn too_old(name: &str, to: &str) -> TooOld {
	TooOld {
		title:  tr!("stage.hosts.runs_an_older_tern", name = AsRef::<str>::as_ref(&name)),
		detail: tr!(
			"stage.hosts.update_tern_on_settings_hosts_update_to",
			name = AsRef::<str>::as_ref(&name),
			to = AsRef::<str>::as_ref(&to),
		),
	}
}

#[derive(Clone, Copy)]
struct ToggleHost;

fn bar_button(ui: &Document) -> NodeId {
	ui.get_element_by_id("tn-host-tab")
		.expect("mounted host button")
}

fn user_input(ui: &Document, card: NodeId) -> Option<NodeId> {
	ui.query_all_in(card, ".tn-hd-user")
		.ok()
		.and_then(|nodes| nodes.into_iter().next())
}

/// The remote button leads the bar. The account follows the bell except in
/// Rail's column, where it sits between the host and session rows.
/// Both keep their own identity as the active session changes.
pub fn mount(app: &mut Tern) {
	let lead = tabbar::lead(app);
	let before = sessions::bar(app);
	let bar = ui!(retain &mut app.ui, lead =>
		<button id="tn-host-tab" class="tn-host-tab" aria-haspopup="dialog" aria-expanded="false" on:click={ToggleHost}/>
	);
	app.ui.insert_before(lead, bar, Some(before));
	let strip = tabbar::strip(app);
	let peers = ui!(retain &mut app.ui, strip =>
		<button id="tn-peers" class="tn-peers" hidden aria-haspopup="dialog" aria-expanded="false" on:click={ToggleHost}/>
	);
	for button in [bar, peers] {
		app.ui.on_action::<ToggleHost>(button, move |doc, _| {
			super::defer(doc, move |app| toggle_popover(app, button));
			true
		});
	}
	app.ui.attach_component_sheets(peers, "tn-hosts", &[HOSTS]);
}

pub(in crate::view) fn install(app: &mut Tern) {
	let bar = bar_button(&app.ui);
	let peers = app
		.ui
		.get_element_by_id("tn-peers")
		.expect("mounted peer stack");
	reactive::install::<Hosts>(&mut app.ui, bar, peers);
	#[cfg(native)]
	app.subscribe(app.stage.root(), &[Capability::Hosts], poll);
}

/// Shows `state` on connection dot `dot` (`.tn-hdot` plus its state
/// class: host buttons, heads, the popover).
pub(super) fn set_dot(doc: &mut Document, dot: NodeId, state: &HostState) {
	let on = dot_class(state);
	doc.add_class(dot, "tn-hdot");
	for class in ["live", "busy", "wait", "failed"] {
		doc.toggle_class(dot, class, class == on);
	}
}

fn dot_class(state: &HostState) -> &'static str {
	match state {
		HostState::Connected => "live",
		HostState::Connecting
		| HostState::Resuming
		| HostState::Stalled
		| HostState::Reconnecting { .. } => "busy",
		HostState::Verify(_) => "wait",
		HostState::Failed(_) => "failed",
	}
}

/// The title of a host control: name, state, then the action.
fn host_title(host: &Host, action: &str) -> String {
	format!("{} · {} · {action}", host.name, host.link.state.describe())
}

impl Reaction for Hosts {
	type Props = NodeId;

	const PHASE: Phase = Phase::Layout;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some(("tn-hosts", &HOSTS));

	fn react(app: &mut Tern, bar: NodeId, &peers: &NodeId, _: Change) {
		let s = &app.session;
		let current = s.host(s.current_host()).filter(|h| !h.is_local());
		let title = current.map_or_default(|h| host_title(h, &tr!("stage.hosts.host_details")));
		let label = current.map_or_default(|h| tr!("stage.hosts.host_named", name = h.name.as_str()));
		ui!(patch &mut app.ui, bar =>
			<button hidden={current.is_none()} title={title} aria-label={label}>
				if let Some(host) = current {
					<span class={format!("tn-hdot {}", dot_class(&host.link.state))} aria-hidden="true"/>
					<span class="nm">{&host.name}</span>
				}
			</button>
		);
		render_stack(app, peers);
		if let Some(pop) = app.hosts.popover {
			if pop
				.invoker
				.is_some_and(|node| app.ui.attr(node, "hidden").is_some())
			{
				// The exit animation would follow the hidden anchor to the origin.
				dismiss_popover(app, false);
			} else if app.session.host(pop.host).is_none() {
				close_popover(app);
			} else {
				render_popover(app);
			}
		}
		sync_dialog(app);
	}
}

// --------------------------------------------------------------- presence

/// Another client attached to a host, as the views show it: the
/// connections with one identity chain (a machine holds one per window it
/// has open there) as one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Other {
	/// Its first connection's id.
	conn:    u64,
	/// Who it is: its origin's principal.
	name:    String,
	/// Its identity chain as `tern whoami` prints it.
	chain:   String,
	/// Since when its first connection came, relative (`just now`, `5 min`,
	/// `2 h`, `3 d`).
	since:   String,
	/// How many connections it holds: one per window.
	windows: usize,
	/// One of them changed the structure last.
	editing: bool,
}

/// The others attached to host `host` from other machines, in the order
/// they came. Windows and scripts on the host itself are its own user's, not
/// someone else's presence: the daemon gives them its local identity.
fn others(app: &Tern, host: HostId) -> Vec<Other> {
	let now = u64::try_from(stencil_time::clock::now().as_millisecond()).unwrap_or_default();
	group_others(app.session.peers(host), app.session.peer_editor(host), now)
}

/// The remote clients among `peers` (in the order they came) as [`Other`]s
/// at `now` (ms since the Unix epoch), `editor` the connection that
/// changed the structure last. Connections with the same identity chain
/// are one: a machine attaches each of its windows on its own, and rows
/// that read the same would tell nothing apart.
fn group_others(
	peers: &[crate::daemon::wire::ClientInfo],
	editor: Option<u64>,
	now: u64,
) -> Vec<Other> {
	use crate::daemon::wire::ClientKind;

	let mut others: Vec<Other> = Vec::new();
	for c in peers.iter().filter(|c| c.kind == ClientKind::Remote) {
		let chain = c.identity.to_string();
		let editing = editor == Some(c.conn);
		if let Some(seen) = others.iter_mut().find(|o| o.chain == chain) {
			seen.windows += 1;
			seen.editing |= editing;
			continue;
		}
		let name = c
			.identity
			.hops
			.first()
			.map_or_default(|h| peer_name(&h.principal));
		let age = i64::try_from(now.saturating_sub(c.since) / 1000).unwrap_or(i64::MAX);
		let since = stencil_time::ago(age, 0, stencil_time::Format::PROSE);
		others.push(Other { conn: c.conn, name, chain, since, windows: 1, editing });
	}
	others
}

/// What a peer is called after the principal of its first hop
/// (`SHA256:… me@laptop`): the key's comment when it has one, else the
/// fingerprint shortened (`SHA256:AbCd…wXyZ`).
fn peer_name(principal: &str) -> String {
	let principal = principal.trim();
	match principal.split_once(char::is_whitespace) {
		Some((_, comment)) => comment.trim().to_owned(),
		None => short_prints(principal),
	}
}

/// `text` with every `SHA256:` fingerprint in it shortened to its first and
/// last four characters (`SHA256:AbCd…wXyZ`): full prints stay in tooltips.
fn short_prints(text: &str) -> String {
	const TAG: &str = "SHA256:";
	text
		.split(' ')
		.map(|word| match word.strip_prefix(TAG) {
			Some(print) if print.chars().count() > 12 => {
				let head: String = print.chars().take(4).collect();
				let tail: String = print.chars().skip(print.chars().count() - 4).collect();
				format!("{TAG}{head}…{tail}")
			},
			_ => word.to_owned(),
		})
		.collect::<Vec<_>>()
		.join(" ")
}

/// `name`'s initial for an avatar (`?` without a letter or digit): the peer
/// stack's, the host popover's, the phone shell's.
pub(super) fn initial(name: &str) -> String {
	name
		.chars()
		.find(|c| c.is_alphanumeric())
		.map_or_else(|| String::from("?"), |c| c.to_uppercase().collect())
}

/// Most initials a peer stack shows before `+N`.
const STACK: usize = 3;

/// Move the button itself so keyboard order follows the visible rows.
fn render_stack(app: &mut Tern, stack: NodeId) {
	let rail = super::shell::layout(app) == Some(crate::settings::Layout::Rail)
		&& !super::vtabs::vertical(app);
	let parent = if rail {
		tabbar::lead(app)
	} else {
		tabbar::strip(app)
	};
	if app.ui.parent(stack) != Some(parent) {
		let before = rail.then(|| sessions::bar(app));
		app.ui.insert_before(parent, stack, before);
	}
	let me = account::signed_in_as(app).map(str::to_owned);
	let next = others(app, app.session.current_host());
	let names: Vec<&str> = next.iter().map(|o| o.name.as_str()).collect();
	let title = match (&me, names.is_empty()) {
		(Some(me), true) => {
			tr!("stage.hosts.signed_in_to_stencil_as", me = AsRef::<str>::as_ref(&me),)
		},
		(Some(me), false) => {
			tr!(
				"stage.hosts.signed_in_to_stencil_as_also_attached",
				me = AsRef::<str>::as_ref(&me),
				names_join = stencil_i18n::Arg::display(&(names.join(", "))),
			)
		},
		(None, _) => tr!(
			"stage.hosts.also_attached_to_this_host",
			names_join = stencil_i18n::Arg::display(&(names.join(", "))),
		),
	};
	let mut avatar = None;
	ui!(patch &mut app.ui, stack =>
		<button hidden={me.is_none() && next.is_empty()} title={&title} aria-label={&title}>
			for other in next.iter().take(STACK), key = other.chain.clone() {
				<span class={tint(other.conn)} aria-hidden="true">{initial(&other.name)}</span>
			}
			if next.len() > STACK {
				<span class="tn-peer-more" aria-hidden="true">{format!("+{}", next.len() - STACK)}</span>
			}
			if let Some(name) = &me {
				<span ref={&mut avatar} class="tn-peer-av tn-me" aria-hidden="true">{initial(name)}</span>
				<span class="tn-peers-nm" aria-hidden="true">{name}</span>
			}
		</button>
	);
	if let Some(node) = avatar {
		paint_avatar(&mut app.ui, node, &app.picture);
	}
}

fn paint_avatar(doc: &mut Document, node: NodeId, picture: &Picture) {
	doc.memo::<Picture, _>(node, picture.shown(), |doc, node| {
		if picture.shown().is_some() {
			picture.paint(doc, node);
		} else {
			doc.remove_class(node, "has-img");
			doc.clear_painted(node);
		}
	});
}

/// A connection keeps its tint across changes in stack order.
fn tint(conn: u64) -> &'static str {
	[
		"tn-peer-av c0",
		"tn-peer-av c1",
		"tn-peer-av c2",
		"tn-peer-av c3",
		"tn-peer-av c4",
		"tn-peer-av c5",
	][(conn % 6) as usize]
}

// ---------------------------------------------------------------- popover

/// Opens the current host's popover, or closes it.
fn toggle_popover(app: &mut Tern, button: NodeId) {
	if app.hosts.popover.is_some() {
		close_popover(app);
		return;
	}
	let host = app.session.current_host();
	let at = app.ui.rect(button).raw();
	open_popover_from(app, host, Some(button), at.x, at.y + at.h + 6.0);
	// The button keeps its open look while its popover shows.
	app.ui.set_attr(button, "aria-expanded", "true");
}

/// Opens host `host`'s popover with its top-left at viewport (`x`, `y`).
pub fn open_popover(app: &mut Tern, host: HostId, x: f32, y: f32) {
	open_popover_from(app, host, None, x, y);
}

/// Opens host `host`'s popover from its control or a viewport point.
fn open_popover_from(app: &mut Tern, host: HostId, invoker: Option<NodeId>, x: f32, y: f32) {
	let prev = app
		.hosts
		.popover
		.map_or_else(|| app.ui.focused(), |_| app.hosts.prev);
	close_popover(app);
	app.hosts.prev = prev;
	super::menus::close(app);
	let body = app.ui.body();
	let ui = &mut app.ui;
	let back = ui.create(Tag::Div);
	ui.append(body, back);
	ui!(patch ui, back =>
		<div class="tn-hp-back" on:pointerdown={move |doc, ev| {
			if ev.target == back {
				super::defer(doc, close_popover);
			}
		}}>
			<div class="tn-hp" role="dialog" aria-label={tr!("stage.hosts.host_2")}
				on:keydown={|doc, ev| popover_key(doc, ev)}/>
		</div>
	);
	ui.attach_component_sheets(back, "tn-hosts", &[HOSTS]);
	wire_popover_actions(ui, back);
	ui.show_top_layer(
		back,
		stencil_ui::top_layer::LayerTier::Popover,
		stencil_ui::top_layer::InputTrap::None,
	);
	ui.on_layer_dismiss(back, |doc| super::defer(doc, close_popover));
	app.hosts.popover = Some(HostPopover { back, host, invoker, at: (x, y) });
	render_popover(app);
	let Some(card) = app.ui.children(back).first().copied() else {
		return;
	};
	app.ui.set_focus_boundary(card, true);
	if let Some(first) = app.ui.tab_stops(card).first().copied() {
		app.ui.focus(first);
	}
}

/// Follows the control that opened the popover as the window resizes.
/// Host headings without a control supply a viewport point instead.
fn place_popover(app: &mut Tern) {
	let Some(pop) = app.hosts.popover else {
		return;
	};
	let Some(card) = app.ui.children(pop.back).first().copied() else {
		return;
	};
	let seated = super::dock::seat(app, card, pop.invoker, pop.at.0, pop.at.1);
	if seated != app.ui.has_class(pop.back, "seated") {
		app.ui.toggle_class(pop.back, "seated", seated);
		if seated {
			// The seated backdrop lets a press through to another dock control.
			// Its own invoker is exempt: that button's click toggles it closed.
			app.ui.set_layer_light_dismiss(pop.back, pop.invoker);
		} else {
			app.ui.set_layer_light_dismiss(pop.back, None);
		}
	}
	if seated {
		return;
	}
	app.ui.remove_class(card, "docked");
	use stencil_ui::top_layer::{Anchor, AnchorGeometry, AnchorPlacement, AnchorSizing};
	let (anchor, gap) = match pop.invoker {
		Some(button) => (Anchor::Node(button), 6.0),
		None => (Anchor::Point([pop.at.0, pop.at.1].into()), 0.0),
	};
	app.ui
		.observe_layer_anchor(card, |doc, node, p: AnchorGeometry| {
			doc.style(node).var(
				"--hp-origin",
				super::dock::anchor(p.reference.center().x, p.bounds.x, p.bounds.w),
			);
		});
	app.ui.set_layer_anchor_sizing(
		card,
		Some(AnchorPlacement {
			anchor,
			prefer: stencil_ui::placement::Side::Below,
			gap,
			margin: EDGE,
		}),
		AnchorSizing::Fixed(stencil_ui::placement::Overflow::Prefer),
	);
}

/// Closes the host popover.
pub fn close_popover(app: &mut Tern) {
	dismiss_popover(app, true);
}

fn dismiss_popover(app: &mut Tern, animate: bool) {
	if let Some(pop) = app.hosts.popover.take()
		&& app.ui.contains(pop.back)
	{
		let back = pop.back;
		if animate {
			// A seated card drains back into the dock first (`dock.css`).
			let card = app.ui.children(back).first().copied().unwrap_or(back);
			app.ui.retire_top_layer(back);
			app.ui.set_attr(back, "inert", true);
			stencil_kit::motion::leave(&mut app.ui, card, move |ui| {
				if ui.contains(back) {
					ui.remove(back);
				}
			});
		} else {
			app.ui.remove(back);
		}
		if let Some(button) = pop.invoker {
			app.ui.set_attr(button, "aria-expanded", "false");
		}
		let prev = app.hosts.prev.take();
		super::stage::return_focus(app, prev);
	}
}

/// Whether the host popover shows (automation).
pub const fn popover_open(app: &Tern) -> bool {
	app.hosts.popover.is_some()
}

/// Esc closes the popover; ↑↓ (Home/End) move between its actions.
fn popover_key(doc: &mut Document, ev: &mut Event) {
	if ev.key == Some(Key::Escape) {
		ev.prevent();
		ev.stop();
		super::defer(doc, close_popover);
		return;
	}
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return;
	}
	let acts = doc.tab_stops(ev.current);
	let Some(last) = acts.len().checked_sub(1) else {
		return;
	};
	let at = acts
		.iter()
		.position(|&a| a == ev.target)
		.unwrap_or_else(|| if ev.key == Some(Key::Down) { last } else { 0 });
	let Some(to) = stencil_kit::list_jump(ev, at, acts.len(), stencil_kit::ListboxQuery::Empty)
	else {
		return;
	};
	stencil_kit::focus::focus(doc, acts[to]);
	ev.prevent();
	ev.stop();
}

#[derive(Clone)]
enum PopoverAction {
	OpenUrl(String),
	Prefs,
	SignOut,
	Retry(HostId),
	NewSession(HostId),
	ShowHost(HostId),
	SwitchHost,
	Disconnect(HostId),
}

fn wire_popover_actions(ui: &mut Document, card: NodeId) {
	ui.on_action::<PopoverAction>(card, |doc, act| {
		let act = act.clone();
		super::defer(doc, move |app| match act {
			PopoverAction::OpenUrl(url) => {
				close_popover(app);
				app.system.open_url(url);
			},
			PopoverAction::Prefs => {
				close_popover(app);
				Command::Preferences.run(app);
			},
			PopoverAction::SignOut => {
				close_popover(app);
				account::sign_out(app);
			},
			PopoverAction::Retry(id) => {
				#[cfg(native)]
				app.session.retry_host(id);
				let _ = id;
				app.render();
			},
			PopoverAction::NewSession(id) => {
				close_popover(app);
				app.session.new_space_on(id, None);
				app.render();
			},
			PopoverAction::ShowHost(id) => {
				close_popover(app);
				app.session.switch_host(id);
				app.render();
			},
			PopoverAction::SwitchHost => {
				close_popover(app);
				Command::SwitchHost.run(app);
			},
			PopoverAction::Disconnect(id) => {
				close_popover(app);
				disconnect(app, id);
			},
		});
		true
	});
}

fn format_title(label: &str, keys: &[Cow<'static, str>]) -> String {
	if keys.is_empty() {
		label.to_owned()
	} else {
		format!("{label}  {}", super::keymap::label(keys))
	}
}

/// Patches the card in place. Each action has its own slot and therefore
/// keeps focus when a different action appears or disappears beside it.
fn render_popover(app: &mut Tern) {
	let Some(HostPopover { back, host: id, .. }) = app.hosts.popover else {
		return;
	};
	let Some(card) = app.ui.children(back).first().copied() else {
		return;
	};
	let Some(host) = app.session.host(id) else {
		return;
	};
	let name = host.name.as_str();
	let state = &host.link.state;
	let named = app.session.named(host);
	let current = app.session.current_host() == id;
	let label = if named {
		tr!("stage.hosts.host_named", name = name)
	} else {
		hosts::this_machine_label().into_owned()
	};
	let line = named.then(|| {
		// The error box below the head already gives the reason.
		let mut line = match state {
			HostState::Failed(error) if !error.is_empty() => {
				tr!("stage.hosts.disconnected").into_owned()
			},
			state => state.describe(),
		};
		if *state == HostState::Connected
			&& let Some(ms) = host_rtt(app, id)
		{
			line = tr!("stage.hosts.ms", line = line.as_str(), ms = stencil_i18n::Arg::display(&ms));
		}
		let address = host.address();
		if !address.is_empty() {
			line.push_str(" · ");
			line.push_str(address);
		}
		line
	});
	let me = account::signed_in_as(app)
		.map(|name| (name.to_owned(), account::profile(), Command::Preferences.keys()));
	let here = others(app, id);
	#[cfg(native)]
	let retry = state.retryable();
	#[cfg(not(native))]
	let retry = false;
	let switch_keys = Command::SwitchHost.keys();
	let switch = tr!("stage.hosts.switch_host");
	let mut avatar = None;
	let ui = &mut app.ui;
	let held = ui
		.focused()
		.filter(|&f| ui.ancestors(f).any(|n| n == card))
		.and_then(|f| {
			ui.tab_stops(card)
				.iter()
				.position(|&row| row == f)
				.map(|i| (f, i))
		});
	ui!(patch ui, card =>
		<div aria-label={label}>
			if let Some((me, (issuer, url), prefs_keys)) = me {
				<div class="tn-hp-me">
					<div class="tn-hp-acct">
						<span ref={&mut avatar} class="tn-peer-av tn-me" aria-hidden="true">{initial(&me)}</span>
						<span class="tn-hp-pid">
							<span class="tn-hp-who">{me}</span>
							<span class="tn-hp-where">{tr!("stage.hosts.stencil_account", host = issuer.as_str())}</span>
						</span>
					</div>
					<div class="tn-hp-acts">
						<button class="tn-hp-act" title={tr!("stage.hosts.opens_your_account_on", host = issuer.as_str())}
							on:click={PopoverAction::OpenUrl(url)}>
							<span class="tn-hp-act-ic" aria-hidden="true"><i:open/></span>
							<span class="lbl">{tr!("stage.hosts.go_to_stencil")}</span>
						</button>
						<button class="tn-hp-act" title={format_title(&tr!("stage.hosts.settings"), &prefs_keys)}
							on:click={PopoverAction::Prefs}>
							<span class="tn-hp-act-ic" aria-hidden="true"><i:sliders/></span>
							<span class="lbl">{tr!("stage.hosts.settings")}</span>
							if !prefs_keys.is_empty() {
								<span class="tn-keys"><Kbds props={Kbds::default().keys(&prefs_keys).plain(true)}/></span>
							}
						</button>
						<button class="tn-hp-act danger" title={tr!("stage.hosts.sign_out")} on:click={PopoverAction::SignOut}>
							<span class="tn-hp-act-ic" aria-hidden="true"><i:{Icon::LogOut}/></span>
							<span class="lbl">{tr!("stage.hosts.sign_out")}</span>
						</button>
					</div>
				</div>
			}
			if let Some(line) = line {
				<div class="tn-hp-head">
					<span class="tn-hp-ic" aria-hidden="true"><i:{if host.is_local() { Icon::Laptop } else { Icon::Server }}/></span>
					<div class="tn-hp-id">
						<div class="tn-hp-name">{name}</div>
						<div class="tn-hp-state">
							<span class={format!("tn-hdot {}", dot_class(state))} aria-hidden="true"/>{line}
						</div>
					</div>
				</div>
				<div class="tn-hp-sec">{tr!("stage.hosts.signed_in_as")}</div>
				if let Some(chain) = &host.link.identity {
					<ol class="tn-hp-chain" aria-label={tr!("stage.hosts.identity_chain")}>
						for (depth, hop) in chain.hops.iter().enumerate(), key = depth {
							<li class="tn-hp-hop">
								<span class="tn-hp-who">{&hop.principal}</span>
								<span class="tn-hp-how">{hop.method.to_string()}</span>
								<span class="tn-hp-where">{hop_destination(hop)}</span>
							</li>
						}
					</ol>
				} else {
					<div class="tn-hp-none">{tr!("stage.hosts.known_once_connected")}</div>
				}
			}
			if !here.is_empty() {
				<div class="tn-hp-sec" title={tr!("stage.hosts.clients_attached_to_this_host_from_other")}>{tr!("stage.hosts.also_attached_here")}</div>
				<ul class="tn-hp-peers" aria-label={tr!("stage.hosts.also_attached")}>
					for other in &here, key = other.chain.clone() {
						<li class="tn-hp-peer" title={&other.chain}>
							<span class={tint(other.conn)} aria-hidden="true">{initial(&other.name)}</span>
							<span class="tn-hp-pid">
								<span class="tn-hp-who">{&other.name}</span>
								<span class="tn-hp-where">{short_prints(&other.chain)}</span>
							</span>
							<span class="tn-hp-since">{format_other_when(other)}</span>
						</li>
					}
				</ul>
			}
			<div class="tn-hp-acts">
				if retry {
					<button class="tn-hp-act" title={tr!("stage.hosts.retry")} on:click={PopoverAction::Retry(id)}>
						<span class="tn-hp-act-ic" aria-hidden="true"><i:refresh/></span>
						<span class="lbl">{tr!("stage.hosts.retry")}</span>
					</button>
				}
				if named {
					<button class="tn-hp-act" title={tr!("stage.hosts.new_session_on", name = name)} on:click={PopoverAction::NewSession(id)}>
						<span class="tn-hp-act-ic" aria-hidden="true"><i:plus/></span>
						<span class="lbl">{tr!("stage.hosts.new_session_on", name = name)}</span>
					</button>
				}
				if !current {
					<button class="tn-hp-act" title={tr!("stage.hosts.show", name = name)} on:click={PopoverAction::ShowHost(id)}>
						<span class="tn-hp-act-ic" aria-hidden="true"><i:layers/></span>
						<span class="lbl">{tr!("stage.hosts.show", name = name)}</span>
					</button>
				}
				<button class="tn-hp-act" title={format_title(&switch, &switch_keys)} on:click={PopoverAction::SwitchHost}>
					<span class="tn-hp-act-ic" aria-hidden="true"><i:server/></span>
					<span class="lbl">{switch}</span>
					if !switch_keys.is_empty() {
						<span class="tn-keys"><Kbds props={Kbds::default().keys(&switch_keys).plain(true)}/></span>
					}
				</button>
				if !host.is_local() {
					<button class="tn-hp-act danger" title={tr!("stage.hosts.disconnect")} on:click={PopoverAction::Disconnect(id)}>
						<span class="tn-hp-act-ic" aria-hidden="true"><i:x/></span>
						<span class="lbl">{tr!("stage.hosts.disconnect")}</span>
					</button>
				}
			</div>
			if let HostState::Failed(error) = state && !error.is_empty() {
				<div class="tn-hp-err">{error}</div>
			}
		</div>
	);
	if let Some(node) = avatar {
		paint_avatar(ui, node, &app.picture);
	}
	if let Some((row, at)) = held
		&& !ui.contains(row)
	{
		let rows = ui.tab_stops(card);
		if let Some(&next) = rows.get(at).or_else(|| rows.last()) {
			ui.focus(next);
		}
	}
	place_popover(app);
}

fn hop_destination(hop: &crate::daemon::identity::Hop) -> String {
	let from = if hop.from.is_empty() {
		String::new()
	} else {
		tr!("stage.hosts.from", hop_from = stencil_i18n::Arg::display(&hop.from))
	};
	format!("{from}→ {}@{}", hop.user, hop.host)
}

fn format_other_when(other: &Other) -> String {
	let mut when = other.since.clone();
	if other.windows > 1 {
		when = tr!(
			"stage.hosts.windows",
			other_windows = stencil_i18n::Arg::display(&other.windows),
			when = AsRef::<str>::as_ref(&when),
		);
	}
	if other.editing {
		when = tr!("stage.hosts.changed_tabs", when = AsRef::<str>::as_ref(&when));
	}
	when
}

/// Host `id`'s round-trip time in whole ms, while connected.
fn host_rtt(app: &Tern, id: HostId) -> Option<u128> {
	let pane = app
		.session
		.panes
		.iter()
		.find(|p| crate::session::hosts::host_of(p.id) == id)?;
	app.session.pane_rtt(pane.id).map(|d| d.as_millis())
}

/// Disconnects from host `id` and says so; it stays saved, to connect to
/// again or to forget ([`forget_saved`]). A cloud machine's host asks first,
/// since disconnecting releases the machine ([`super::cloud`]).
pub fn disconnect(app: &mut Tern, id: HostId) {
	let Some((name, address)) = app
		.session
		.host(id)
		.filter(|h| !h.is_local())
		.map(|h| (h.name.clone(), h.address().to_owned()))
	else {
		return;
	};
	#[cfg(desktop)]
	if let Some(machine) = super::cloud::machine_of(app, id).map(|m| m.sandbox.clone()) {
		super::ask::discard(app, id, machine, &name);
		return;
	}
	#[cfg(native)]
	app.session.detach_host(id);
	// A host is saved once it first connected: one that never did is gone.
	let saved = !app.session.is_ephemeral()
		&& crate::daemon::remote::hosts()
			.iter()
			.any(|h| h.spec.to_string() == address);
	stencil_kit::toast(
		&mut app.ui,
		&tr!("stage.hosts.disconnected_from", name = AsRef::<str>::as_ref(&name)),
		&if saved {
			tr!("phone.hosts.its_sessions_keep_running_there_settings_hosts_can")
		} else {
			tr!("stage.hosts.its_sessions_keep_running_there")
		},
	);
	app.render();
}

// ------------------------------------------------------------ the palette

/// Opens the palette's Hosts scope to `pick` a host.
pub fn open_pick(app: &mut Tern, pick: Pick) {
	palette::open(app);
	app.hosts.pick = pick;
	app.hosts.beside = None;
	palette::set_scope(app, palette::Scope::Hosts);
}

/// Runs the palette's pick on host `id`.
///
/// Switching to a host that failed to connect and has no session in the
/// window connects to it again (its sessions show once it attaches): its row
/// is the way back to a host whose first connection failed, which has no
/// session to open its host menu (and Retry) from.
pub fn pick(app: &mut Tern, id: HostId) {
	#[cfg(native)]
	if app.hosts.pick == Pick::Switch
		&& app
			.session
			.host(id)
			.is_some_and(|h| matches!(h.link.state, HostState::Failed(_)))
		&& app.session.host_spaces(id).is_empty()
	{
		app.session.retry_host(id);
		app.render();
		return;
	}
	match app.hosts.pick {
		Pick::Switch => app.session.switch_host(id),
		Pick::NewSession => {
			app.session.new_space_on(id, None);
		},
		Pick::Disconnect => return disconnect(app, id),
		// Its rows are saved hosts ([`pick_saved`]).
		Pick::Forget => {},
		#[cfg(desktop)]
		Pick::Update => {
			app.hosts.pick = Pick::Switch;
			return update::start(app, id);
		},
		#[cfg(not(desktop))]
		Pick::Update => {},
	}
	app.hosts.pick = Pick::Switch;
	app.render();
}

/// Connects to or asks to forget saved host `n` from the palette.
pub fn pick_saved(app: &mut Tern, n: usize) {
	let pick = mem::take(&mut app.hosts.pick);
	#[cfg(native)]
	if let Some(saved) = app.hosts.saved.get(n) {
		match pick {
			Pick::Switch => connect_saved(app, &saved.spec.to_string()),
			Pick::Forget => {
				let spec = saved.spec.clone();
				let name = saved.name.clone().unwrap_or_else(|| spec.name());
				forget_saved(app, &spec, &name);
			},
			_ => {},
		}
	}
	#[cfg(wasm)]
	let _ = (pick, n);
}

/// Connects to a saved address from the palette or the Hosts settings.
#[cfg(native)]
pub(super) fn connect_saved(app: &mut Tern, address: &str) {
	if let Err(error) = app.session.add_host(address) {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Error,
			&tr!("prefs.hosts.could_not_connect"),
			&error,
		);
	}
	app.render();
}

/// Reads the saved hosts not in the window for the palette's rows about to
/// be listed: as the pick opens, then only once a host joined or left the
/// window, not on every keystroke.
pub(super) fn sync_saved(app: &mut Tern) {
	if !matches!(app.hosts.pick, Pick::Switch | Pick::Forget) || app.session.is_ephemeral() {
		return;
	}
	let shown = app.session.hosts().iter().map(|h| h.address());
	if let Some(beside) = &app.hosts.beside
		&& shown.clone().eq(beside.iter().map(String::as_str))
	{
		return;
	}
	let beside: Vec<String> = shown.map(str::to_owned).collect();
	let mut saved = crate::daemon::remote::hosts();
	saved.retain(|h| !beside.contains(&h.spec.to_string()));
	app.hosts.saved = saved;
	app.hosts.beside = Some(beside);
}

/// Forget…: asks first, saying exactly what goes, then takes host `spec`
/// (shown as `name`) out of the saved hosts and un-pins its key; one in the
/// window is disconnected too. An Undo toast pins the key again and saves
/// the host under its name, where it was in the list.
///
/// The way to remove a host that is saved but not connected: Settings ›
/// Hosts' saved rows and the palette's Forget saved host… call it.
#[cfg(native)]
pub(crate) fn forget_saved(app: &mut Tern, spec: &crate::daemon::remote::HostSpec, name: &str) {
	use stencil_window::system::{DialogResult, MessageBox, MessageKind};
	let address = spec.to_string();
	let who = if name == address {
		address
	} else {
		format!("{name} ({address})")
	};
	let question = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.hosts.forget_host").into_owned()),
		message:  tr!("stage.hosts.forget", name = AsRef::<str>::as_ref(&name)),
		detail:   Some(format!(
			"Removes {who} from your saved hosts and un-pins its host key. What runs on {name} keeps \
			 running; add the host again to see it."
		)),
		buttons:  vec![
			tr!("stage.hosts.forget_2").into_owned(),
			tr!("stage.hosts.cancel").into_owned(),
		],
		default:  1,
		cancel:   Some(1),
		checkbox: None,
	};
	let (spec, name) = (spec.clone(), name.to_owned());
	crate::view::ask::message_box_then(app, question, move |app: &mut Tern, result| {
		if matches!(result, DialogResult::Message { button: 0, .. }) {
			forget_now(app, &spec, &name);
		}
	});
	app.render();
}

/// Forgets host `spec`, shown as `name` ([`forget_saved`], once confirmed).
#[cfg(native)]
pub(crate) fn forget_now(app: &mut Tern, spec: &crate::daemon::remote::HostSpec, name: &str) {
	use crate::daemon::remote;
	let address = spec.to_string();
	let saved = if app.session.is_ephemeral() {
		Vec::new()
	} else {
		remote::hosts()
	};
	let found = saved.iter().enumerate().find(|(_, h)| &h.spec == spec);
	let at = found.map(|(at, _)| at);
	let stored = found.and_then(|(_, h)| h.name.clone());
	let shown = app
		.session
		.hosts()
		.iter()
		.find(|h| h.address() == address)
		.map(|h| h.id);
	match shown {
		Some(id) => app.session.disconnect_host(id),
		// A session that saves no hosts has none to forget.
		None if app.session.is_ephemeral() => return,
		None => {
			if let Err(error) = remote::remove_host(spec) {
				stencil_kit::toast_level(
					&mut app.ui,
					stencil_kit::ToastLevel::Error,
					&tr!("stage.hosts.could_not_forget", name = AsRef::<str>::as_ref(&name)),
					&error.to_string(),
				);
				return;
			}
		},
	}
	let pins = unpin(app, spec);
	super::prefs::refresh(app);
	app.render();
	let (spec, name) = (spec.clone(), name.to_owned());
	super::phone_sheet::undo_toast(
		app,
		&tr!("stage.hosts.forgot", name = AsRef::<str>::as_ref(&name),),
		move |app| {
			if let Some(known) = known_hosts(app) {
				for (authority, fingerprint) in &pins {
					if let Err(error) = known.trust(authority, fingerprint) {
						tracing::warn!(error = %error, "cannot pin host key again");
					}
				}
			}
			let again = match shown {
				Some(_) => app
					.session
					.add_host(&address)
					.map(|id| app.session.rename_host(id, &name)),
				None => remote::add_host(&spec)
					.and_then(|()| remote::rename_host(&spec, stored.as_deref()))
					.map_err(|error| error.to_string()),
			}
			.and_then(|()| {
				at.map_or(Ok(()), |at| remote::move_host(&spec, at))
					.map_err(|error| error.to_string())
			});
			if let Err(error) = again {
				stencil_kit::toast_level(
					&mut app.ui,
					stencil_kit::ToastLevel::Error,
					&tr!("stage.hosts.could_not_add_again", name = AsRef::<str>::as_ref(&name)),
					&error,
				);
			}
			super::prefs::refresh(app);
			app.render();
		},
	);
}

/// Tern's pinned host keys (none in a session that saves nothing).
#[cfg(native)]
fn known_hosts(app: &Tern) -> Option<stencil_net::pins::KnownHosts> {
	(!app.session.is_ephemeral())
		.then(crate::daemon::remote::known_hosts_path)
		.flatten()
		.map(stencil_net::pins::KnownHosts::at)
}

/// Un-pins the keys pinned for `spec`'s host (any port), unless another
/// saved host on that machine still goes by them; the pins removed, as
/// `(authority, fingerprint)`.
#[cfg(native)]
fn unpin(app: &mut Tern, spec: &crate::daemon::remote::HostSpec) -> Vec<(String, String)> {
	let Some(known) = known_hosts(app) else {
		return Vec::new();
	};
	if crate::daemon::remote::hosts()
		.iter()
		.any(|h| h.spec.host.eq_ignore_ascii_case(&spec.host))
	{
		return Vec::new();
	}
	let authority = spec.authority();
	let host = authority
		.rsplit_once(':')
		.map_or(authority.as_str(), |(host, _)| host);
	let pins = pins_of(&known, &[host]);
	for (authority, _) in &pins {
		if let Err(error) = known.forget(authority) {
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Error,
				&tr!("stage.hosts.could_not_forget_the_key"),
				&error.to_string(),
			);
		}
	}
	pins
}

/// The pins of the host going by any of `names` (any port), and every other
/// way to it pinned to the same key (its relay endpoint id, its other
/// addresses), as `(authority, fingerprint)` in file order.
#[cfg(native)]
pub(crate) fn pins_of(
	known: &stencil_net::pins::KnownHosts,
	names: &[&str],
) -> Vec<(String, String)> {
	let entries = known.entries();
	let keys: Vec<&str> = entries
		.iter()
		.filter(|(pinned, _)| {
			let at = pinned
				.rsplit_once(':')
				.map_or(pinned.as_str(), |(host, _)| host);
			names.iter().any(|name| at.eq_ignore_ascii_case(name))
		})
		.map(|(_, fingerprint)| fingerprint.as_str())
		.collect();
	entries
		.iter()
		.filter(|(_, fingerprint)| keys.contains(&fingerprint.as_str()))
		.cloned()
		.collect()
}

/// The sub-label of host `host` in the palette: its state, its sessions,
/// whether it is the current one.
pub fn describe(app: &Tern, host: &Host) -> String {
	let n = app.session.host_spaces(host.id).len();
	let sessions = tr!("stage.hosts.session_count", count = n);
	let current = if app.session.current_host() == host.id {
		tr!("stage.hosts.current")
	} else {
		std::borrow::Cow::Borrowed("")
	};
	let state = match &host.link.state {
		HostState::Connected if host.is_local() => hosts::this_machine_label().into_owned(),
		state => state.describe(),
	};
	tr!("stage.hosts.availability", state = &state, sessions = &sessions, current = &current)
}

// -------------------------------------------------------------- the dialog

#[derive(Clone)]
enum DialogAction {
	Scan,
	Cancel,
	Retry,
	Primary,
	Trust,
	Copy,
	Peer(String),
	Ssh(String),
	#[cfg(desktop)]
	Setup(setup::Action),
}

fn wire_dialog(doc: &mut Document, owner: NodeId) {
	doc.on_action::<DialogAction>(owner, |doc, action| {
		let action = action.clone();
		super::defer(doc, move |app| match action {
			DialogAction::Scan => scan_code(app),
			DialogAction::Cancel => cancel_dialog(app),
			DialogAction::Retry => {
				commit_fields(app);
				submit(app);
			},
			DialogAction::Primary => press_primary(app),
			DialogAction::Trust => trust(app),
			DialogAction::Copy => copy_print(app),
			DialogAction::Peer(address) => pick_suggestion(app, address, false),
			DialogAction::Ssh(alias) => pick_suggestion(app, alias, true),
			#[cfg(desktop)]
			DialogAction::Setup(action) => action.run(app),
		});
		true
	});
}

fn pick_suggestion(app: &mut Tern, address: String, ssh: bool) {
	commit_fields(app);
	let host = app.hosts.dialog.host;
	app.ui.set_input_value(host, &address);
	app.hosts.dialog.ssh_pick = ssh.then_some(address);
	if app.hosts.dialog.sheet.is_some() {
		super::touch::haptic(app, super::touch::Haptic::Selection);
	}
	sync_dialog(app);
	app.ui.focus(app.hosts.dialog.host);
}

/// Mounts the Add remote host wizard into a kit dialog or the phone sheet.
fn mount_dialog(app: &mut Tern, title: &str) {
	if super::phone::on(app) {
		use super::phone_sheet::{self, Dismiss, Spec};

		let spec = Spec::new(title)
			.dismiss(Dismiss::Cancel)
			.large_only()
			.class("tn-hs")
			.skins(&[HOSTS, super::prefs::PHONE_SETTINGS_HOSTS])
			.on_close(|app: &mut Tern| {
				app.hosts.dialog.sheet = None;
				if dialog_open(app) {
					cancel_dialog(app);
				}
			});
		phone_sheet::open(app, spec, |app, parts| {
			let sheet = Sheet { foot: parts.foot, trusting: None };
			wire_dialog(&mut app.ui, parts.foot);
			app.hosts.dialog.sheet = Some(sheet);
			mount_fields(app, parts.page);
			// phone_sheet measures the foot as its builder returns.
			render_primary(&mut app.ui, parts.foot, true, false, false, Primary::Connect, "");
		});
		return;
	}
	let body = app.ui.body();
	let handle = stencil_kit::Dialog::new(tr!("stage.hosts.add_remote_host"))
		.no_cancel()
		.dismiss_on_backdrop()
		.on_close(|doc| super::defer(doc, cancel_dialog))
		.on_escape(|doc| {
			#[cfg(desktop)]
			if doc
				.get_element_by_id("hostdlg")
				.is_some_and(|layer| doc.attr(layer, "data-setup").is_some())
			{
				super::defer(doc, setup::back);
				return true;
			}
			#[cfg(not(desktop))]
			let _ = doc;
			false
		})
		.open(&mut app.ui, body);
	app.ui.set_attr(handle.layer, "id", "hostdlg");
	app.ui.add_class(handle.layer, "tn-host-layer");
	app.ui.add_class(handle.card, "tn-host-dialog");
	app.ui
		.attach_component_sheets(handle.layer, stencil_kit::DIALOG_HOST, &[HOSTS]);
	app.hosts.dialog.handle = Some(handle);
	mount_fields(app, handle.body);
}

/// The kit fields own their live edits. Only the two input identities are
/// needed across renders (to read a draft, prefill a selection and focus).
fn mount_fields(app: &mut Tern, parent: NodeId) {
	let d = &mut app.hosts.dialog;
	let phone = d.sheet.is_some();
	let ui = &mut app.ui;
	d.card = ui!(retain ui, parent =>
		<div class="tn-hd" class:tn-hs-card={phone} on:keydown={|doc, ev| dialog_key(doc, ev)}/>
	);
	wire_dialog(ui, d.card);
	let (step, host_row, user_row) = address_fields(ui, d.card, phone, false);
	let (host_row, user_row) = if phone {
		(host_row, user_row)
	} else {
		(
			stencil_kit::form::stack(ui, host_row, &tr!("stage.hosts.host")).control,
			stencil_kit::form::stack(ui, user_row, &tr!("stage.hosts.act_as")).control,
		)
	};
	let host = stencil_kit::TextField::<()>::default()
		.label(tr!("stage.hosts.host_address"))
		.placeholder(if phone {
			tr!("stage.hosts.spark_devbox_local_10_0_0_4")
		} else {
			tr!("stage.hosts.ssh_host_hostname_or_ip_port_or")
		})
		.render(ui, host_row);
	ui.on_action::<FieldAction>(host.root, |doc, act| {
		if matches!(act, FieldAction::Input(_)) {
			super::defer(doc, sync_dialog);
			return true;
		}
		false
	});
	d.host = host.input;
	let user = stencil_kit::TextField::<()>::default()
		.label(tr!("stage.hosts.user_to_act_as"))
		.placeholder(if phone {
			tr!("stage.hosts.act_as_your_user_there")
		} else {
			tr!("stage.hosts.your_user_there")
		})
		.render(ui, user_row)
		.input;
	ui.add_class(user, "tn-hd-user");
	for field in [host.input, user] {
		ui.set_attr(field, "data-commit-on-blur", true);
	}
	#[cfg(not(hosts))]
	{
		match crate::device::key(&stencil_secrets::secrets()) {
			Ok(key) => show_device_key(ui, step, &crate::device::public_line(&key)),
			Err(error) => tracing::warn!(error = %error, "cannot load device key"),
		}
	}
	#[cfg(hosts)]
	let _ = step;
}

/// The field wells remain mounted even while verification or setup takes
/// the card, so returning to the address never replaces a draft.
fn address_fields(
	ui: &mut Document,
	card: NodeId,
	phone: bool,
	hidden: bool,
) -> (NodeId, NodeId, NodeId) {
	let mut host = NodeId::default();
	let mut user = NodeId::default();
	let step = ui!(retain ui, card =>
		<div class="tn-hd-step" hidden={hidden}>
			if phone {
				<div ref={&mut host} class="tn-hs-field"><i:server/></div>
				<div class="tn-hs-hint">{tr!("stage.hosts.ssh_host_hostname_ip_port_or_endpoint")}</div>
				<div ref={&mut user} class="tn-hs-field user"><i:user/></div>
			} else {
				<div class="tn-hd-head">
					<span class="tn-hd-ic" aria-hidden="true"><i:server/></span>
					<div>
						<div class="tn-hd-t">{tr!("stage.hosts.add_remote_host")}</div>
						<div class="tn-hd-s">{tr!("stage.hosts.a_machine_you_can_ssh_into_which")} <code>"tern remote serve"</code> "."</div>
					</div>
				</div>
				<div ref={&mut host} class="tn-hd-field-slot"/>
				<div ref={&mut user} class="tn-hd-field-slot"/>
			}
		</div>
	);
	(step, host, user)
}

/// Closes what shows the dialog: the kit dialog, or the phone sheet.
fn close_shown(app: &mut Tern) {
	if let Some(handle) = app.hosts.dialog.handle.take() {
		handle.close(&mut app.ui);
	}
	if app.hosts.dialog.sheet.take().is_some() {
		super::phone_sheet::close(app);
	}
}

/// The fingerprint's Copy: the whole `SHA256:…` to the clipboard.
fn copy_print(app: &mut Tern) {
	let d = &app.hosts.dialog;
	let print = match d
		.pending
		.and_then(|host| app.session.resolve_host(host))
		.map(|h| &h.link.state)
	{
		Some(HostState::Verify(print)) => print,
		_ => {
			let Some(print) = d.sheet.as_ref().and_then(|sheet| sheet.trusting.as_ref()) else {
				return;
			};
			print
		},
	};
	app.ui.copy(print.clone());
	stencil_kit::toast_level(
		&mut app.ui,
		stencil_kit::ToastLevel::Info,
		&tr!("stage.hosts.copied"),
		"",
	);
}

/// `fingerprint` (`SHA256:Vn8Rt2Lw…`) in the 4-character blocks the phone
/// compares it by, its algorithm prefix dropped (the last block may be
/// shorter).
pub fn fingerprint_blocks(fingerprint: &str) -> Vec<&str> {
	let digest = fingerprint
		.split_once(':')
		.map_or(fingerprint, |(_, digest)| digest);
	let mut blocks = Vec::with_capacity(digest.len().div_ceil(4));
	let mut rest = digest;
	while !rest.is_empty() {
		let end = rest.char_indices().nth(4).map_or(rest.len(), |(at, _)| at);
		let (block, tail) = rest.split_at(end);
		blocks.push(block);
		rest = tail;
	}
	blocks
}

/// Opens Add remote host with `address` filled in (and, in a window, looks
/// for peers on the tailnet and hosts in `~/.ssh/config`).
pub fn open_dialog(app: &mut Tern, address: &str) {
	if dialog_open(app)
		&& address.is_empty()
		&& app.hosts.dialog.pending.is_none()
		&& !setting_up(app)
	{
		// Already adding a host: keep the draft the user is editing and
		// put focus back in it instead of clearing both fields.
		palette::close(app);
		close_popover(app);
		let host = app.hosts.dialog.host;
		app.ui.focus(host);
		sync_dialog(app);
		return;
	}
	open_titled(app, address, &tr!("stage.hosts.add_host"));
}

/// Opens the dialog on host `id`'s key to verify (the phone's Hosts list
/// Verify): the fingerprint in blocks, Cancel and Trust and connect.
pub fn open_verify(app: &mut Tern, id: HostId) {
	let Some(host) = app.session.host(id) else {
		return;
	};
	let (address, title) =
		(host.address().to_owned(), tr!("stage.hosts.verify", host_name = host.name.as_str(),));
	open_titled(app, &address, &title);
	follow(app, id);
}

/// Opens the dialog with `~/.ssh/config` host `alias` picked: its primary
/// button sets it up over SSH (the phone's Hosts list Set up).
pub fn open_setup(app: &mut Tern, alias: &str) {
	open_dialog(app, alias);
	app.hosts.dialog.ssh_pick = Some(alias.to_owned());
	sync_dialog(app);
}

/// The others attached to host `host` from other machines, for the phone's
/// host page: who (the principal), their identity chain, and since when.
pub fn attached_here(app: &Tern, host: HostId) -> Vec<(String, String, String)> {
	others(app, host)
		.into_iter()
		.map(|o| (o.name, o.chain, o.since))
		.collect()
}

/// Opens the dialog titled `title` (the phone sheet's) with `address`.
fn open_titled(app: &mut Tern, address: &str, title: &str) {
	palette::close(app);
	close_popover(app);
	#[cfg(desktop)]
	setup::cancel(app);
	if !app.hosts.dialog.open {
		mount_dialog(app, title);
	}
	let d = &mut app.hosts.dialog;
	d.pending = None;
	#[cfg(native)]
	{
		d.ours = false;
	}
	#[cfg(desktop)]
	{
		d.added = None;
		d.replaces = None;
	}
	d.error = None;
	if let Some(sheet) = &mut d.sheet {
		sheet.trusting = None;
	}
	d.ssh_pick = None;
	d.open = true;
	let (card, host) = (d.card, d.host);
	app.ui.set_input_value(host, address);
	if let Some(user) = user_input(&app.ui, card) {
		app.ui.set_input_value(user, "");
	}
	#[cfg(native)]
	if !app.session.is_ephemeral() {
		discover(app);
	}
	sync_dialog(app);
	app.ui.focus(host);
}

#[cfg(not(hosts))]
fn show_device_key(ui: &mut Document, address: NodeId, line: &str) {
	let copied = line.to_owned();
	ui!(retain ui, address =>
		<div class="tn-hd-dev">
			<span class="tn-hd-l">{tr!("stage.hosts.this_device")}</span>
			<code class="tn-hd-key" title={line}>{line}</code>
			<button class="btn sm quiet" on:click={move |doc, _| {
				doc.copy(copied.clone());
				stencil_kit::toast_level(
					doc,
					stencil_kit::ToastLevel::Info,
					&tr!("stage.hosts.copied_this_device_s_key"),
					&tr!("stage.hosts.add_it_to_ssh_authorized_keys_on"),
				);
			}}>{tr!("stage.hosts.copy")}</button>
		</div>
	);
}

/// Scan code: closes the dialog for the scanner, which pairs with the host
/// whose "Connect from mobile" code it reads.
fn scan_code(app: &mut Tern) {
	cancel_dialog(app);
	#[cfg(native)]
	super::scan::open(app);
}

/// Whether the dialog shows.
pub const fn dialog_open(app: &Tern) -> bool {
	app.hosts.dialog.open
}

/// Lists the hosts in `~/.ssh/config`, then looks for peers, on a worker
/// thread (`poll` takes them).
#[cfg(native)]
fn discover(app: &mut Tern) {
	let (tx, rx) = flume::unbounded();
	let wake = app.service_wake(crate::view::services::Capability::Hosts);
	let spawned =
		stencil_thread::Builder::new("tern-discover", stencil_thread::Qos::User).spawn(move || {
			let _span = tracing::debug_span!("host_discovery").entered();
			tracing::debug!("host discovery started");
			#[cfg(hosts)]
			let ssh = stencil_net::proof::ssh_config::ssh_hosts(&crate::session::home_dir());
			#[cfg(not(hosts))]
			let ssh = Vec::new();
			let _ = tx.send(Found::Ssh(ssh));
			wake.wake();
			let peers = crate::daemon::remote::discover()
				.into_iter()
				.map(|p| {
					let detail = match &p.source {
						crate::daemon::remote::PeerSource::Configured => {
							tr!("stage.hosts.connection_configured").into_owned()
						},
						crate::daemon::remote::PeerSource::Tailscale { os, login, online } => {
							let seen = if *online {
								std::borrow::Cow::Borrowed("")
							} else {
								tr!("stage.hosts.connection_offline")
							};
							tr!(
								"stage.hosts.tailnet",
								os = AsRef::<str>::as_ref(&os),
								login = AsRef::<str>::as_ref(&login),
								seen = &seen,
							)
						},
					};
					Peer { name: p.name, address: p.spec.to_string(), detail }
				})
				.collect();
			let _ = tx.send(Found::Peers(peers));
			wake.wake();
		});
	match spawned {
		Ok(_) => app.hosts.dialog.discover = Some(rx),
		Err(error) => tracing::warn!(error = %error, "cannot spawn host discovery worker"),
	}
}

/// Takes what discovery found and the running setup's news (called on
/// wakes).
#[cfg(native)]
fn poll(app: &mut Tern) {
	while let Some(rx) = &app.hosts.dialog.discover
		&& let Ok(found) = rx.try_recv()
	{
		match found {
			Found::Ssh(hosts) => set_ssh_hosts(app, hosts),
			Found::Peers(peers) => set_peers(app, peers),
		}
	}
	#[cfg(hosts)]
	{
		setup::poll(app);
		update::poll(app);
	}
}

/// Lists `hosts` (`~/.ssh/config` aliases) in the dialog, but those added
/// already.
pub fn set_ssh_hosts(app: &mut Tern, hosts: Vec<String>) {
	app.hosts.dialog.ssh = hosts;
	sync_dialog(app);
	// The phone's Hosts page lists them too.
	if super::phone::on(app) && super::prefs::is_open(app) {
		super::prefs::refresh(app);
	}
}

/// The hosts in `~/.ssh/config` not added yet (the phone's Hosts page
/// offers to set them up); looks for them once in a window when none are
/// known.
pub fn ssh_suggestions(app: &mut Tern) -> Vec<String> {
	#[cfg(native)]
	if app.hosts.dialog.ssh.is_empty()
		&& app.hosts.dialog.discover.is_none()
		&& !app.hosts.dialog.open
		&& !app.hosts.dialog.looked
		&& !app.session.is_ephemeral()
	{
		app.hosts.dialog.looked = true;
		discover(app);
	}
	app.hosts
		.dialog
		.ssh
		.iter()
		.filter(|alias| !added(app, alias))
		.cloned()
		.collect()
}

/// Lists `peers` in the dialog.
pub fn set_peers(app: &mut Tern, peers: Vec<Peer>) {
	app.hosts.dialog.found = peers;
	#[cfg(native)]
	{
		app.hosts.dialog.discover = None;
	}
	sync_dialog(app);
}

/// Whether discovery still runs.
const fn discovering(app: &Tern) -> bool {
	#[cfg(native)]
	{
		app.hosts.dialog.discover.is_some()
	}
	#[cfg(wasm)]
	{
		let _ = app;
		false
	}
}

/// Arrow navigation sets a list's Tab stop by value rather than position.
struct TabStop(String);

fn tab_stop<'a>(ui: &Document, list: NodeId, mut choices: impl Iterator<Item = &'a str>) -> usize {
	ui.state::<TabStop>(list)
		.and_then(|selected| choices.position(|value| value == selected.0))
		.unwrap_or_default()
}

/// While discovery is running, show skeletons until the first results
/// arrive. Peers keep their focus and identity through narrowing and refresh.
fn render_peers(ui: &mut Document, address: NodeId, peers: &[Peer], query: &str, looking: bool) {
	ui!(retain ui, address => <div class="tn-hd-sec">{tr!("stage.hosts.on_your_tailnet")}</div>);
	let list = ui!(retain ui, address =>
		<div class="tn-hd-peers" role="listbox" aria-label={tr!("stage.hosts.discovered_hosts")}/>
	);
	let found = peers
		.iter()
		.filter(|p| narrows(query, &p.name) || narrows(query, &p.address));
	let selected = tab_stop(ui, list, found.clone().map(|p| p.address.as_str()));
	let empty = found.clone().next().is_none();
	ui!(patch ui, list =>
		<div>
			if empty {
				if !peers.is_empty() {
					<div class="tn-hd-none">{tr!("stage.hosts.no_host_on_your_tailnet_by_that")}</div>
				} else if looking {
					for i in 0..2, key = i {
						<div class="tn-hd-skel" aria-hidden="true"><span/><span/></div>
					}
				} else {
					<div class="tn-hd-none">{tr!("stage.hosts.no_tern_hosts_on_your_tailnet_type")}</div>
				}
			} else {
				for (i, peer) in found.enumerate(), key = peer.address.clone() {
					<button class="tn-hd-peer" role="option" aria-selected="false"
						title={format!("{} · {}", peer.address, peer.detail)} data-choice={&peer.address}
						tabindex={if i == selected { "0" } else { "-1" }}
						on:click={DialogAction::Peer(peer.address.clone())}>
						<i:server aria-hidden="true"/>
						<span class="nm">{&peer.name}</span>
						<span class="sub">{&peer.detail}</span>
					</button>
				}
			}
		</div>
	);
}

/// What the phone sheet's host field says, lowercased: the suggestions
/// narrow to it as it is typed (empty in the kit dialog, which lists all).
fn typed(app: &Tern) -> String {
	if app.hosts.dialog.sheet.is_none() {
		return String::new();
	}
	app.ui
		.input_value(app.hosts.dialog.host)
		.trim()
		.to_lowercase()
}

/// Whether a suggestion named `name` stays for `query` (lowercase): it
/// contains it.
fn narrows(query: &str, name: &str) -> bool {
	query.is_empty() || name.to_lowercase().contains(query)
}

/// Whether `alias` names a remote host added already: by its name, or the
/// host in its address.
fn added(app: &Tern, alias: &str) -> bool {
	app.session
		.hosts()
		.iter()
		.filter(|h| !h.is_local())
		.any(|h| {
			let address = h.address();
			let host = address.rsplit_once('@').map_or(address, |(_, host)| host);
			let host = host.rsplit_once(':').map_or(host, |(name, _)| name);
			h.name.eq_ignore_ascii_case(alias) || host.eq_ignore_ascii_case(alias)
		})
}

/// A picked alias remains selected even as suggestions reorder.
fn render_ssh(ui: &mut Document, address: NodeId, hosts: &[&str], picked: Option<&str>) {
	ui!(retain ui, address =>
		<div class="tn-hd-sec" hidden={hosts.is_empty()}>{tr!("stage.hosts.in_your_ssh_config")}</div>
	);
	let list = ui!(retain ui, address =>
		<div class="tn-hd-peers ssh" role="listbox" aria-label={tr!("stage.hosts.hosts_in_your_ssh_config")}/>
	);
	let selected = tab_stop(ui, list, hosts.iter().copied());
	ui!(patch ui, list =>
		<div hidden={hosts.is_empty()}>
			for (i, alias) in hosts.iter().copied().enumerate(), key = alias.to_owned() {
				<button class="tn-hd-peer" role="option" data-choice={alias}
					aria-selected={if picked == Some(alias) { "true" } else { "false" }}
					title={tr!("stage.hosts.set_up_over_ssh", alias = alias)}
					tabindex={if i == selected { "0" } else { "-1" }}
					on:click={DialogAction::Ssh(alias.to_owned())}>
					<i:terminal aria-hidden="true"/>
					<span class="nm">{alias}</span>
					<span class="sub">{tr!("stage.hosts.ssh_not_set_up")}</span>
				</button>
			}
		</div>
	);
}

/// The `~/.ssh/config` host the field names: the one picked while the
/// field still says it, or in the phone sheet one not added yet that it
/// names exactly (typing its name picks it).
fn ssh_named(app: &Tern) -> Option<String> {
	let d = &app.hosts.dialog;
	let typed = app.ui.input_value(d.host).trim();
	if let Some(alias) = d.ssh_pick.as_ref().filter(|alias| *alias == typed) {
		return Some(alias.clone());
	}
	d.sheet.as_ref()?;
	d.ssh
		.iter()
		.find(|alias| alias.as_str() == typed && !added(app, alias))
		.cloned()
}

/// The address to connect to: the host field with the user field's user.
fn address(app: &Tern) -> String {
	let d = &app.hosts.dialog;
	let host = app.ui.input_value(d.host).trim().to_owned();
	let user = user_input(&app.ui, d.card)
		.map_or_else(String::new, |user| app.ui.input_value(user).trim().to_owned());
	let user = crate::daemon::remote::escape_user(&user);
	match host.split_once('@') {
		_ if user.is_empty() => host,
		Some((_, rest)) => format!("{user}@{rest}"),
		None => format!("{user}@{host}"),
	}
}

/// Commits compositions the keyboard still shows in the dialog's fields, so
/// an action that reads them sees the typed text (and a blurring field never
/// loses it).
fn commit_fields(app: &mut Tern) {
	let host = app.hosts.dialog.host;
	app.ui.commit_composition(host);
	if let Some(user) = user_input(&app.ui, app.hosts.dialog.card) {
		app.ui.commit_composition(user);
	}
}

/// Connect: adds the host (or retries the one waiting). Another one the dialog
/// waited on is given up, unless the window had it before.
fn submit(app: &mut Tern) {
	app.hosts.dialog.error = None;
	let address = address(app);
	if address.is_empty() {
		show_error(app, &tr!("stage.hosts.type_a_host_name_or_pick_one"));
		return;
	}
	#[cfg(native)]
	{
		let shown = app.session.hosts().len();
		match app.session.add_host(&address) {
			Ok(id) => {
				let host = app.session.host(id).expect("just added").instance();
				if app.hosts.dialog.pending == Some(host) {
					app.render();
					return;
				}
				let ours = app.session.hosts().len() > shown;
				if app.hosts.dialog.ours {
					drop_pending(app);
				}
				let d = &mut app.hosts.dialog;
				d.pending = Some(host);
				d.ours = ours;
			},
			Err(error) => show_error(app, &error),
		}
	}
	#[cfg(wasm)]
	show_error(app, &tr!("stage.hosts.a_browser_tab_reaches_only_the_machine"));
	app.render();
}

/// What the primary button does now: set up a host picked from
/// `~/.ssh/config` while the host field still names it, or one a plain
/// connect failed to reach or log in to; else connect.
fn primary(app: &Tern) -> Primary {
	if !SETUP {
		return Primary::Connect;
	}
	let d = &app.hosts.dialog;
	let failed = d
		.pending
		.and_then(|host| app.session.resolve_host(host))
		.is_some_and(|h| h.settable && matches!(h.link.state, HostState::Failed(_)));
	let picked = ssh_named(app).is_some();
	if failed {
		Primary::SetUpInstead
	} else if picked {
		Primary::SetUp
	} else {
		Primary::Connect
	}
}

/// The primary button (↵ from a field): connects, or sets up over SSH.
fn press_primary(app: &mut Tern) {
	commit_fields(app);
	match primary(app) {
		Primary::Connect => submit(app),
		Primary::SetUp | Primary::SetUpInstead => {
			#[cfg(desktop)]
			setup::start_typed(app);
		},
	}
}

/// The address step's actions are in the sheet's foot on the phone.
fn render_primary(
	ui: &mut Document,
	parent: NodeId,
	phone: bool,
	hidden: bool,
	busy: bool,
	primary: Primary,
	host: &str,
) {
	let retry = primary == Primary::SetUpInstead;
	let label = if phone && primary == Primary::SetUp {
		Cow::Owned(tr!(
			"stage.hosts.set_up_over_ssh_2",
			host_trim = stencil_i18n::Arg::display(&host.trim())
		))
	} else {
		Cow::Borrowed(primary.label())
	};
	ui!(retain ui, parent =>
		<div class={if phone { "tn-hs-foot" } else { "tn-hd-foot" }} hidden={hidden}>
			<button class={if phone { "tn-hs-pill tp-press" } else { "btn sm quiet" }}
				hidden={!stencil_platform::camera::SUPPORTED} on:click={DialogAction::Scan}>
				<i:scan-qr/>{tr!("stage.hosts.scan_code")}
			</button>
			if !phone {
				<span class="grow"/>
				<button class="btn sm quiet" on:click={DialogAction::Cancel}>{tr!("stage.hosts.cancel")}<Kbd key="esc"/></button>
			}
			<button class={if phone { "tn-hs-pill tp-press" } else { "btn sm quiet" }}
				hidden={!retry} on:click={DialogAction::Retry}>
				if phone { <i:refresh/> }
				{tr!("stage.hosts.retry")}
			</button>
			<button class={if phone { "ps-primary tp-press" } else { "btn sm" }} class:busy={busy}
				aria-busy={if busy { "true" } else { "false" }} on:click={DialogAction::Primary}>
				<span>{label}</span>
				if !phone { <Kbd key="↵"/> }
			</button>
		</div>
	);
}

/// Trust and connect: pins the waiting host's key.
fn trust(app: &mut Tern) {
	#[cfg(native)]
	if let Some(host) = app
		.hosts
		.dialog
		.pending
		.and_then(|h| app.session.resolve_host(h))
	{
		let id = host.id;
		if let Some(sheet) = &mut app.hosts.dialog.sheet
			&& let HostState::Verify(print) = &host.link.state
		{
			sheet.trusting = Some(print.clone());
		}
		app.session.trust_host(id);
	}
	app.render();
}

/// Drops the host the dialog waits on, unless it connected. One saved before
/// stays saved; one only this dialog's setup saved is forgotten.
#[cfg(native)]
fn drop_pending(app: &mut Tern) {
	let d = &mut app.hosts.dialog;
	#[cfg(desktop)]
	let added = d.added.take();
	let Some(host) = d.pending.take().and_then(|h| app.session.resolve_host(h)) else {
		return;
	};
	if host.link.state == HostState::Connected {
		return;
	}
	let id = host.id;
	#[cfg(desktop)]
	if added == Some(host.instance()) {
		app.session.disconnect_host(id);
		return;
	}
	// Connecting saves a host only once it attached: a new one leaves nothing.
	app.session.detach_host(id);
}

/// Cancel: a host not connected yet is dropped ([`drop_pending`]), a setup
/// running stops.
fn cancel_dialog(app: &mut Tern) {
	#[cfg(desktop)]
	setup::cancel(app);
	let d = &mut app.hosts.dialog;
	d.open = false;
	#[cfg(native)]
	{
		d.discover.take();
		drop_pending(app);
	}
	close_shown(app);
	app.render();
}

/// The dialog's keys: ↵ connects, sets up (or trusts) from a field;
/// ↑↓ (Home/End) move between the
/// listed hosts, ↵ on one picks it, ↵ on a button presses it.
fn dialog_key(doc: &mut Document, ev: &mut Event) {
	let on_button = doc.closest(ev.target, "button") == Some(ev.target);
	if on_button && doc.has_class(ev.target, "tn-hd-peer") && peer_key(doc, ev) {
		ev.prevent();
		ev.stop();
		return;
	}
	match ev.key {
		Some(Key::Enter) if on_button => return,
		Some(Key::Enter) => {
			ev.prevent();
			ev.stop();
			super::defer(doc, dialog_enter);
		},
		_ => {},
	}
}

/// Whether the host the dialog waits on has a key to verify.
fn verifying(app: &Tern) -> bool {
	app.hosts
		.dialog
		.pending
		.and_then(|host| app.session.resolve_host(host))
		.is_some_and(|h| matches!(h.link.state, HostState::Verify(_)))
}

fn dialog_enter(app: &mut Tern) {
	let verifying = verifying(app);
	#[cfg(desktop)]
	if !verifying && setup::showing(app) {
		setup::enter(app);
		return;
	}
	if verifying {
		trust(app);
	} else {
		press_primary(app);
	}
}

/// ↑↓ Home End on a listed host (a tailnet peer, a `~/.ssh/config` host):
/// focus moves to another in its list and makes it the list's Tab stop;
/// `false` for other keys.
fn peer_key(doc: &mut Document, ev: &Event) -> bool {
	if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
		return false;
	}
	let Some(list) = doc.parent(ev.target) else {
		return false;
	};
	let peers = doc.children(list).to_vec();
	let Some(at) = peers.iter().position(|&p| p == ev.target) else {
		return false;
	};
	let Some(to) = stencil_kit::list_jump(ev, at, peers.len(), stencil_kit::ListboxQuery::Empty)
	else {
		return false;
	};
	if let Some(choice) = doc.attr(peers[to], "data-choice").and_then(|v| v.text()) {
		doc.set_state(list, TabStop(choice.into_owned()));
	}
	for (i, &p) in peers.iter().enumerate() {
		doc.set_attr(p, "tabindex", if i == to { "0" } else { "-1" });
	}
	stencil_kit::focus::focus(doc, peers[to]);
	true
}

/// Shows the host window a `tern://attach` link names (`tern remote
/// attach` has Tern open one) in this window, connecting to the saved
/// host first when the window has none of it
/// ([`Session::attach_host_window`](crate::session::Session::attach_host_window));
/// a toast says why when it can't. `false` for any other link.
#[cfg(desktop)]
pub fn open_url(app: &mut Tern, url: &str) -> bool {
	use crate::daemon::remote::attach;
	if !attach::is_link(url) {
		return false;
	}
	match attach::Link::parse(url) {
		Some(link) => {
			tracing::info!(host = %link.host, "attaching to a host's window from a link");
			if let Err(error) = app.session.attach_host_window(&link.host, link.window) {
				stencil_kit::toast_level(
					&mut app.ui,
					stencil_kit::ToastLevel::Error,
					&tr!("stage.hosts.couldn_t_attach_to", host = link.host.as_str()),
					&error,
				);
			}
		},
		None => {
			tracing::warn!(url, "not an attach link Tern takes");
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Error,
				&tr!("stage.session_link.tern_can_t_open_this_link"),
				&tr!("stage.hosts.not_a_link_to_a_host_window"),
			);
		},
	}
	app.render();
	true
}

/// Waits on host `id` (automation: the dialog follows a staged host).
pub fn follow(app: &mut Tern, id: HostId) {
	app.hosts.dialog.error = None;
	app.hosts.dialog.pending = app.session.host(id).map(Host::instance);
	sync_dialog(app);
}

/// Opens the dialog setting `destination` up over SSH with no engine
/// behind it (automation: [`setup_events`] plays its news).
#[cfg(desktop)]
pub fn stage_setup(app: &mut Tern, destination: &str) {
	if !dialog_open(app) {
		open_dialog(app, destination);
	}
	setup::stage(app, destination);
}

/// Plays setup news `events` on the setup the dialog shows (automation).
#[cfg(desktop)]
pub fn setup_events(app: &mut Tern, events: Vec<crate::daemon::remote::SetupEvent>) {
	setup::apply(app, events);
}

/// Shows `error` under the fields.
fn show_error(app: &mut Tern, error: &str) {
	app.hosts.dialog.error = Some(error.to_owned());
	sync_dialog(app);
}

/// Whether the dialog shows a setup's steps.
const fn setting_up(app: &Tern) -> bool {
	#[cfg(desktop)]
	{
		setup::showing(app)
	}
	#[cfg(not(desktop))]
	{
		let _ = app;
		false
	}
}

/// Follows the waiting host: busy while connecting, the fingerprint to
/// verify, the error when it failed (offering to set it up over SSH when
/// that may help); closed on its sessions once attached. A setup shows its
/// steps instead of the address.
fn sync_dialog(app: &mut Tern) {
	if !dialog_open(app) {
		return;
	}
	let host = app
		.hosts
		.dialog
		.pending
		.and_then(|h| app.session.resolve_host(h));
	if host.is_none() {
		// It left the window: the next host in its slot is not the one the
		// dialog waited on.
		app.hosts.dialog.pending = None;
		#[cfg(desktop)]
		{
			app.hosts.dialog.added = None;
		}
	}
	if let Some(host) = host
		&& host.link.state == HostState::Connected
	{
		let message = tr!("stage.hosts.connected_to", name = host.name.as_str());
		#[cfg(native)]
		let id = host.id;
		#[cfg(desktop)]
		setup::cancel(app);
		app.hosts.dialog.pending = None;
		app.hosts.dialog.open = false;
		#[cfg(native)]
		app.hosts.dialog.discover.take();
		if app.hosts.dialog.sheet.is_some() {
			super::touch::haptic(app, super::touch::Haptic::Success);
		}
		close_shown(app);
		stencil_kit::toast(
			&mut app.ui,
			&message,
			&tr!("stage.hosts.its_sessions_are_in_the_tab_list"),
		);
		super::stage::focus_grid(app);
		// Connecting opened a new session there: its running ones may be
		// what the user came for.
		#[cfg(native)]
		super::picker::offer_host_windows(app, id);
		return;
	}

	let state = host.map(|h| &h.link.state);
	let mut trust_failed = false;
	if let Some(sheet) = &mut app.hosts.dialog.sheet
		&& !matches!(state, Some(HostState::Connecting | HostState::Resuming))
		&& sheet.trusting.take().is_some()
	{
		trust_failed = matches!(state, Some(HostState::Failed(_)));
	}
	let d = &app.hosts.dialog;
	let foot = d.sheet.as_ref().map(|sheet| sheet.foot);
	let phone = foot.is_some();
	let approved = d.sheet.as_ref().and_then(|sheet| sheet.trusting.as_deref());
	let fingerprint = match state {
		Some(HostState::Verify(print)) => Some(print.as_str()),
		_ => approved,
	};
	let verifying = fingerprint.is_some();
	let busy = matches!(
		state,
		Some(HostState::Connecting | HostState::Resuming | HostState::Reconnecting { .. })
	);
	let error = d.error.as_deref().or_else(|| match state {
		Some(HostState::Failed(message)) => Some(message.as_str()),
		_ => None,
	});
	let setup = setting_up(app);
	let hide_address = verifying || setup;
	let query = typed(app);
	let ssh: Vec<_> = d
		.ssh
		.iter()
		.filter(|alias| !added(app, alias) && narrows(&query, alias))
		.map(String::as_str)
		.collect();
	let picked = if phone { ssh_named(app) } else { None };
	let looking = discovering(app);
	let action = primary(app);
	let ui = &mut app.ui;
	if let Some(handle) = d.handle {
		ui.set_attr(handle.layer, "data-setup", setup);
	}
	let (address, ..) = address_fields(ui, d.card, phone, hide_address);
	if phone {
		render_error(ui, address, error, true);
		render_ssh(ui, address, &ssh, picked.as_deref());
	}
	render_peers(ui, address, &d.found, &query, looking);
	if !phone {
		render_ssh(ui, address, &ssh, None);
		render_error(ui, address, error, false);
	}
	render_primary(
		ui,
		foot.unwrap_or(address),
		phone,
		hide_address,
		busy,
		action,
		picked.as_deref().unwrap_or_default(),
	);
	render_verify(
		ui,
		d.card,
		foot,
		host.map_or("", |h| h.name.as_str()),
		fingerprint,
		approved.is_some(),
	);
	#[cfg(desktop)]
	setup::sync(app, verifying);
	if trust_failed {
		super::touch::haptic(app, super::touch::Haptic::Error);
	}
}

fn render_error(ui: &mut Document, parent: NodeId, error: Option<&str>, phone: bool) {
	ui!(retain ui, parent =>
		<div class="tn-hd-err" role={phone.then_some("alert")} hidden={error.is_none()}>{error.unwrap_or_default()}</div>
	);
}

fn render_verify(
	ui: &mut Document,
	card: NodeId,
	foot: Option<NodeId>,
	name: &str,
	fingerprint: Option<&str>,
	trusting: bool,
) {
	let phone = foot.is_some();
	let step = ui!(retain ui, card =>
		<div class="tn-hd-step" hidden={fingerprint.is_none()}>
			if let Some(print) = fingerprint {
				<div class="tn-hd-head">
					<span class="tn-hd-ic warn" aria-hidden="true"><i:key/></span>
					<div>
						if phone {
							<div class="tn-hd-t">{tr!("stage.hosts.check_s_key", name = name)}</div>
							<div class="tn-hd-s">{tr!("stage.hosts.first_connection_compare_it_with_the_one")} <code>"tern remote serve"</code> " printed there. Tern remembers it and refuses a different key later."</div>
						} else {
							<div class="tn-hd-t">{tr!("stage.hosts.verify_s_host_key", name = name)}</div>
							<div class="tn-hd-s">{tr!("stage.hosts.first_connection_compare_this_fingerprint_with_the")} <code>"tern remote serve"</code> " printed on that machine. Tern remembers it and refuses a different key later."</div>
						}
					</div>
				</div>
				if phone {
					<div class="tn-hs-fp">
						<div class="tn-hs-fp-h">
							<span class="tn-hs-fp-k">{tr!("stage.hosts.sha256")}</span>
							<button class="tn-hs-copy tp-press tp-btn" on:click={DialogAction::Copy}><i:copy/>{tr!("stage.hosts.copy")}</button>
						</div>
						<div class="tn-hs-blocks" role="list" aria-label={print}>
							for (i, block) in fingerprint_blocks(print).into_iter().enumerate(), key = i {
								<span class="tn-hs-blk" role="listitem">
									<span class="n" aria-hidden="true">{i + 1}</span>{block}
								</span>
							}
						</div>
					</div>
					<div class="tn-hs-note">{tr!("stage.hosts.doesn_t_match_cancel_something_answered_as", name = name)}</div>
				} else {
					<div class="tn-hd-print" aria-label={print}>{grouped_print(print)}</div>
				}
			}
		</div>
	);
	let parent = foot.unwrap_or(step);
	ui!(retain ui, parent =>
		<div class={if phone { "tn-hs-foot" } else { "tn-hd-foot" }} hidden={fingerprint.is_none()}>
			if !phone {
				<button class="btn sm quiet" title={tr!("stage.hosts.copy_the_fingerprint")} on:click={DialogAction::Copy}><i:copy/>{tr!("stage.hosts.copy")}</button>
				<span class="grow"/>
			}
			<button class={if phone { "tn-hs-pill tp-press" } else { "btn sm quiet" }} on:click={DialogAction::Cancel}>
				{tr!("stage.hosts.cancel")}
				if !phone { <Kbd key="esc"/> }
			</button>
			<button class={if phone { "ps-primary tp-press" } else { "btn sm" }} on:click={DialogAction::Trust}
				class:busy={trusting} aria-busy={if trusting { "true" } else { "false" }}>
				if phone {
					<i:shield/><span>{if trusting { tr!("stage.hosts.connecting") } else { tr!("stage.hosts.trust_and_connect") }}</span>
				} else {
					{tr!("stage.hosts.trust_and_connect")}<Kbd key="↵"/>
				}
			</button>
		</div>
	);
}

/// Desktop text wraps between groups, never inside one.
fn grouped_print(print: &str) -> String {
	let groups = fingerprint_blocks(print).join(" ");
	match print.split_once(':') {
		Some((algorithm, _)) if !algorithm.is_empty() => format!("{algorithm}: {groups}"),
		_ => groups,
	}
}

/// The host popover's state for automation: its host, and the dialog's
/// step.
pub fn state(app: &Tern) -> serde_json::Value {
	let dialog = dialog_open(app).then(|| {
		let host = app
			.hosts
			.dialog
			.pending
			.and_then(|h| app.session.resolve_host(h));
		#[cfg(desktop)]
		let setup = setup::state(app);
		#[cfg(not(desktop))]
		let setup = serde_json::Value::Null;
		serde_json::json!({
			"address": address(app),
			"host": host.map(|h| h.name.clone()),
			"state": host.map(|h| h.link.state.describe()),
			"peers": app.hosts.dialog.found.len(),
			"ssh": app.hosts.dialog.ssh.len(),
			"primary": primary(app).label(),
			"setup": setup,
		})
	});
	serde_json::json!({
		"current": app.session.host(app.session.current_host()).map(|h| h.name.clone()),
		"hosts": app.session.hosts().iter().map(|h| serde_json::json!({
			"name": h.name,
			"address": h.address(),
			"state": h.link.state.describe(),
			"sessions": app.session.host_spaces(h.id).len(),
			"identity": h.link.identity.as_ref().map(ToString::to_string),
			"tern": h.service().map(|s| s.version),
			"update": update_state(app, h.id),
		})).collect::<Vec<_>>(),
		"popover": app.hosts.popover.and_then(|pop| app.session.host(pop.host)).map(|h| h.name.clone()),
		"dialog": dialog,
	})
}

/// How host `id` is offered an update, or how its update goes, for
/// automation.
#[cfg(desktop)]
fn update_state(app: &Tern, id: HostId) -> serde_json::Value {
	if let Some(status) = update::status(app, id) {
		return serde_json::Value::String(update::describe(&status));
	}
	match update::offered(app, id) {
		Some(crate::daemon::remote::Upgrade::Link) => serde_json::json!("link"),
		Some(upgrade) => serde_json::json!(upgrade.command()),
		None => serde_json::Value::Null,
	}
}

/// None: this client updates no host.
#[cfg(not(desktop))]
const fn update_state(_: &Tern, _: HostId) -> serde_json::Value {
	serde_json::Value::Null
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn fingerprints_split_into_numbered_four_character_blocks() {
		assert_eq!(fingerprint_blocks("SHA256:Vn8Rt2Lw5Kq1Xz7Mp3Hs9Bd4Fj6Gc0Ya2Ue8Ti1Ro5"), [
			"Vn8R", "t2Lw", "5Kq1", "Xz7M", "p3Hs", "9Bd4", "Fj6G", "c0Ya", "2Ue8", "Ti1R", "o5"
		]);
		assert_eq!(fingerprint_blocks("abcdefgh"), ["abcd", "efgh"]);
		assert!(fingerprint_blocks("SHA256:").is_empty());
	}

	#[test]
	fn peers_go_by_key_comment_else_a_short_fingerprint() {
		let print = "SHA256:AbCdEfGhIjKlMnOpQrStUvWxYz0123456789abcdefg";
		assert_eq!(peer_name(&format!("{print} me@laptop")), "me@laptop");
		assert_eq!(peer_name(&format!("{print}  ")), "SHA256:AbCd…defg");
		assert_eq!(peer_name(print), "SHA256:AbCd…defg");
		assert_eq!(peer_name("me@github"), "me@github", "a tailscale login stays");
		assert_eq!(
			short_prints(&format!("{print} me@laptop → can@box")),
			"SHA256:AbCd…defg me@laptop → can@box"
		);
		assert_eq!(short_prints("SHA256:short"), "SHA256:short");
	}

	/// A machine attached with several windows (one connection each) is
	/// one row saying how many, not as many rows that read the same; another
	/// machine with the same key stays a row of its own, and the host's own
	/// windows are none.
	#[test]
	fn a_machines_windows_are_one_presence_row() {
		use crate::daemon::{
			identity::{Hop, Identity, Method},
			wire::{ClientInfo, ClientKind},
		};

		let client = |conn: u64, from: &str, kind: ClientKind| ClientInfo {
			conn,
			window: Some(String::new()),
			identity: Identity {
				hops: vec![Hop::new("SHA256:k me@laptop", Method::SshKey, from, "box", "me")],
			},
			kind,
			since: 0,
			controls: false,
		};
		let peers = [
			client(18, "100.64.0.2", ClientKind::Remote),
			client(19, "100.64.0.2", ClientKind::Remote),
			client(20, "100.64.0.3", ClientKind::Remote),
			client(21, "100.64.0.2", ClientKind::Remote),
			client(22, "", ClientKind::Window),
		];
		let others = group_others(&peers, Some(21), 0);
		let rows: Vec<(u64, usize, bool)> = others
			.iter()
			.map(|o| (o.conn, o.windows, o.editing))
			.collect();
		assert_eq!(rows, [(18, 3, true), (20, 1, false)]);
		assert!(others.iter().all(|o| o.name == "me@laptop"));
	}

	#[cfg(native)]
	#[test]
	fn phone_add_host_keeps_typed_entries_through_discovery_and_error() {
		use std::path::PathBuf;

		use stencil_ui::InputEvent;

		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		crate::view::phone::Script::Phone(None)
			.run(&mut app)
			.expect("phone client");
		app.render();
		open_dialog(&mut app, "");
		app.render();
		let host = app.hosts.dialog.host;
		let user = user_input(&app.ui, app.hosts.dialog.card).expect("user field");
		app.ui.focus(host);
		app.ui.handle_input(InputEvent::Text("10.0.0.4".into()));
		app.ui.dispatch_pending();
		app.drain_deferred();
		app.ui.focus(user);
		app.ui.handle_input(InputEvent::Text("me".into()));
		app.ui.dispatch_pending();
		app.drain_deferred();
		assert_eq!(app.ui.input_value(host), "10.0.0.4");
		assert_eq!(app.ui.input_value(user), "me");

		set_ssh_hosts(&mut app, vec!["spark".into()]);
		set_peers(&mut app, vec![Peer {
			name:    "devbox".into(),
			address: "10.0.0.5:8376".into(),
			detail:  "tailnet".into(),
		}]);
		app.render();
		open_dialog(&mut app, "");
		app.render();
		assert_eq!(app.ui.input_value(host), "10.0.0.4", "discovery and reopening kept the address");
		assert_eq!(app.ui.input_value(user), "me", "discovery and reopening kept the username");

		app.ui.set_input_value(host, "10.0.0.4:notaport");
		press_primary(&mut app);
		app.ui.dispatch_pending();
		app.drain_deferred();
		app.render();
		assert!(app.hosts.dialog.error.is_some(), "the invalid port reports an error");
		assert_eq!(app.ui.input_value(host), "10.0.0.4:notaport", "the error kept the address");
		assert_eq!(app.ui.input_value(user), "me", "the error kept the username");
		assert_eq!(app.hosts.dialog.pending, None);
		assert!(
			!app
				.session
				.hosts()
				.iter()
				.any(|h| h.address().contains("10.0.0.4")),
			"nothing was added"
		);

		#[cfg(desktop)]
		{
			stage_setup(&mut app, "spark");
			open_dialog(&mut app, "");
			assert!(!setting_up(&app), "Add host returns from setup to the address form");
		}
	}

	#[cfg(native)]
	#[test]
	fn phone_add_host_keeps_typed_and_composing_fields() {
		use std::path::PathBuf;

		use stencil_ui::InputEvent;

		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		crate::view::phone::Script::Phone(None)
			.run(&mut app)
			.expect("phone client");
		app.render();
		open_dialog(&mut app, "");
		app.render();
		let host = app.hosts.dialog.host;
		let user = user_input(&app.ui, app.hosts.dialog.card).expect("user field");

		// The Android keyboard holds an address as composing text until the
		// field commits it; switching to the username commits it into the draft.
		app.ui.focus(host);
		app.ui
			.handle_input(InputEvent::Preedit { text: "10.0.0.4:notaport".into(), cursor: None });
		assert_eq!(app.ui.input_value(host), "", "composing, not committed yet");
		app.ui.focus(user);
		assert_eq!(app.ui.input_value(host), "10.0.0.4:notaport", "focus left the host field");
		assert!(app.ui.node(host).input().preedit().is_none());

		// A username still composing survives discovery and a redraw.
		app.ui
			.handle_input(InputEvent::Preedit { text: "me".into(), cursor: None });
		set_ssh_hosts(&mut app, vec!["spark".into()]);
		set_peers(&mut app, vec![Peer {
			name:    "devbox".into(),
			address: "10.0.0.5:8376".into(),
			detail:  "tailnet".into(),
		}]);
		app.ui.dispatch_pending();
		app.drain_deferred();
		app.render();
		assert_eq!(app.ui.input_value(host), "10.0.0.4:notaport");
		assert_eq!(
			app.ui.node(user).input().preedit().map(|p| p.text.as_str()),
			Some("me"),
			"the username composition stays in the field"
		);

		// Connect commits the composing username before validating; the error
		// keeps both entries instead of clearing them.
		press_primary(&mut app);
		app.ui.dispatch_pending();
		app.drain_deferred();
		app.render();
		assert_eq!(app.ui.input_value(host), "10.0.0.4:notaport");
		assert_eq!(app.ui.input_value(user), "me");
		assert!(app.ui.node(user).input().preedit().is_none());
		assert!(app.hosts.dialog.error.is_some(), "the invalid port reports an error");
		assert_eq!(app.hosts.dialog.pending, None);
		assert!(
			!app
				.session
				.hosts()
				.iter()
				.any(|h| h.address().contains("10.0.0.4")),
			"nothing was added"
		);
	}

	#[cfg(native)]
	#[test]
	fn a_remote_sessions_account_menu_follows_the_avatar_not_the_host() {
		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let host = app.session.stage_host("me@devbox").expect("a host");
		app.session.set_host_state(host, HostState::Connected);
		app.session.new_space_on(host, None);
		account::Script::SignedIn { name: None, picture: None }
			.run(&mut app)
			.expect("sign in");
		app.ui.set_viewport(1120.0, 780.0, 1.0);
		app.render();
		stencil_window::update(&mut app, 1000.0);
		let avatar = app.ui.get_element_by_id("tn-peers").unwrap();
		let bell = super::super::inbox::badge_button(&app).unwrap();
		assert!(app.ui.rendered(bar_button(&app.ui)));
		toggle_popover(&mut app, avatar);
		let menu = app.ui.query_all(".tn-hp").unwrap()[0];
		for (time, width) in [(1500.0, 1120.0), (2000.0, 1440.0)] {
			app.ui.set_viewport(width, 780.0, 1.0);
			stencil_window::update(&mut app, time);
			let button = app.ui.rect(avatar).raw();
			let card = app.ui.rect(menu).raw();
			assert!(button.x >= app.ui.rect(bell).raw().right());
			assert!(card.x <= button.center().x && card.right() >= button.center().x);
			assert!(card.right() <= width && card.y >= button.bottom());
		}
	}

	#[cfg(native)]
	#[test]
	fn losing_the_last_peer_only_dismisses_the_menu_opened_from_the_stack() {
		use super::super::remoteworld::Remote;
		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let host = app.session.stage_host("me@devbox").unwrap();
		app.session.set_host_state(host, HostState::Connected);
		app.session.new_space_on(host, None);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let stack = app.ui.get_element_by_id("tn-peers").unwrap();
		for button in [stack, bar_button(&app.ui)] {
			Remote::PeerJoin("studio".into(), "alice@github".into())
				.run(&mut app)
				.unwrap();
			stencil_window::update(&mut app, 1000.0);
			assert!(app.ui.rendered(stack));
			toggle_popover(&mut app, button);
			assert!(popover_open(&app));
			Remote::PeerLeave("studio".into()).run(&mut app).unwrap();
			assert_eq!(popover_open(&app), button != stack);
			assert_eq!(app.ui.query_all(".tn-hp").unwrap().is_empty(), button == stack);
		}
	}

	#[cfg(native)]
	#[test]
	fn rail_keeps_the_host_before_the_account_in_both_visual_and_keyboard_order() {
		use crate::{
			session::Session,
			settings::{Layout, Settings, TabOrientation},
		};

		let settings = Settings { tabs: TabOrientation::Horizontal, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let host = app.session.stage_host("me@devbox").unwrap();
		app.session.set_host_state(host, HostState::Connected);
		app.session.new_space_on(host, None);
		account::Script::SignedIn { name: None, picture: None }
			.run(&mut app)
			.unwrap();
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let account = app.ui.get_element_by_id("tn-peers").unwrap();
		let host = bar_button(&app.ui);
		for (time, layout) in [(1000.0, Layout::Rail), (2000.0, Layout::Tiles)] {
			app.session.set_layout(layout);
			app.render();
			stencil_window::update(&mut app, time);
			let stops = app.ui.tab_stops(tabbar::strip(&app));
			let index = |button| stops.iter().position(|&node| node == button).unwrap();
			if layout == Layout::Rail {
				assert_eq!(index(account), index(host) + 1);
				assert!(app.ui.rect(host).raw().bottom() <= app.ui.rect(account).raw().y);
			} else {
				let bell = super::super::inbox::badge_button(&app).unwrap();
				assert!(index(account) > index(bell));
				assert!(app.ui.rect(account).raw().x >= app.ui.rect(bell).raw().right());
			}
		}
	}

	#[cfg(native)]
	#[test]
	fn this_machines_popover_names_it_only_while_sessions_run_elsewhere_too() {
		use std::path::PathBuf;

		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let host = app.session.stage_host("me@devbox").expect("a host");
		app.session.set_host_state(host, HostState::Connected);
		app.render();
		let local = app
			.session
			.host(hosts::LOCAL)
			.expect("this machine")
			.name
			.clone();
		let shown = |app: &Tern| {
			let card = app.ui.query_all(".tn-hp").expect("parses");
			app.ui.text_content(card[0])
		};

		open_popover(&mut app, hosts::LOCAL, 0.0, 0.0);
		let text = shown(&app);
		assert!(!text.contains(&local), "every session runs here: {text}");
		assert!(text.contains("Switch host"), "the other hosts stay a press away: {text}");

		app.session.new_space_on(host, None);
		app.render();
		let text = shown(&app);
		assert!(
			text.contains(&format!("New session on {local}")),
			"named once sessions span: {text}"
		);
	}
}
