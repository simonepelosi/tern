//! Commit peek: a glass card anchored under a git block's graph row.
//!
//! It shows the commit's author, date, subject, first body line, refs and
//! full SHA. A force click on the row (or one of its ref chips) opens it,
//! and so does Space on the selected commit; Esc, Space again or a press
//! outside closes it. One peek is open in the window at a time.
//!
//! On the phone a long press on a row lifts the peek over the commit's
//! grouped actions instead ([`open_phone`]); tapping it opens the commit.

use std::borrow::Cow;

use stencil_git::model::{Commit, Signature, SignatureStatus, short};
use stencil_i18n::tr;
use stencil_ui::{
	Document, Event, EventKind, NodeId, Tag, TimerId, css::Property as P, input::HoverWatch,
	top_layer::LayerTier, ui,
};
use tern_icons::Icon;

use super::{avatar::AuthorAvatar, code, fmt, menus, ref_label};
use crate::view::Tern;

/// Gap between the card and the viewport edge (px).
const EDGE: f32 = 8.0;
/// Gap between the card and its row (px).
const GAP: f32 = 4.0;
/// Hover intent delay before opening the passive commit hover card (ms,
/// `ui.now`).
const HOVER_DELAY_MS: f64 = 350.0;
/// Hover intent delay before opening the signature details popover (ms,
/// `ui.now`).
const SIG_HOVER_DELAY_MS: f64 = 260.0;
/// Grace period when moving the pointer from anchor to popover (ms, `ui.now`).
const LEAVE_MS: f64 = 180.0;

/// Pending hover-intent timer anchored to an element.
#[derive(Clone, Copy, Debug)]
struct PendingHover {
	owner:      NodeId,
	timer:      TimerId,
	entered_at: f64,
}

/// An open floating signature or commit-hover popover.
#[derive(Clone, Copy, Debug)]
struct OpenPopover {
	pop:    NodeId,
	anchor: NodeId,
	pinned: bool,
	leave:  Option<TimerId>,
}

/// The open commit peek, signature details popover, and passive commit hover
/// card.
#[derive(Clone, Copy, Debug, Default)]
pub struct PeekView {
	/// The `.pop.gb-peek` card.
	pop:        Option<NodeId>,
	/// The `.pop.gb-sig-pop` signature details popover.
	sig:        Option<OpenPopover>,
	/// Pending hover-intent timer for the signature popover.
	sig_wait:   Option<PendingHover>,
	/// The `.pop.gb-hover` passive commit hover card.
	hover:      Option<OpenPopover>,
	/// Pending hover-intent timer for the passive commit hover card.
	hover_wait: Option<PendingHover>,
}

/// Data shown in the passive Commit Hover Card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoverCommit {
	/// Full commit SHA (shortened for display).
	pub sha:       String,
	/// Commit subject line (rendered with code spans and emoji shortcodes).
	pub subject:   String,
	/// Author display name.
	pub author:    String,
	/// Author email (for avatar lookup).
	pub email:     String,
	/// Commit Unix timestamp (seconds).
	pub time:      i64,
	/// Preformatted relative time (used by GitHub commits when already
	/// formatted).
	pub ago:       Option<String>,
	/// Optional commit signature.
	pub signature: Option<Signature>,
}

impl HoverCommit {
	/// Builds a hover card payload from a git graph [`Commit`].
	pub fn from_commit(c: &Commit) -> Self {
		Self {
			sha:       c.id.clone(),
			subject:   c.subject.clone(),
			author:    c.author.clone(),
			email:     c.email.clone(),
			time:      c.time,
			ago:       None,
			signature: c.signature.as_deref().cloned(),
		}
	}
}

/// Icon representing a commit signature verification state.
pub const fn sig_icon(status: SignatureStatus) -> Icon {
	match status {
		SignatureStatus::Good => Icon::Shield,
		_ => Icon::ShieldAlert,
	}
}

/// CSS tone class (`good`, `warn`, `bad`) for a commit signature state.
pub const fn sig_tone(status: SignatureStatus) -> &'static str {
	if status.is_good() {
		"good"
	} else if status.is_bad() {
		"bad"
	} else {
		"warn"
	}
}

/// Short localized verification status title for a commit signature.
pub fn sig_title(status: SignatureStatus) -> Cow<'static, str> {
	match status {
		SignatureStatus::Good => tr!("git.sig.verified"),
		SignatureStatus::Bad => tr!("git.sig.bad"),
		SignatureStatus::GoodUnknown => tr!("git.sig.unverified"),
		SignatureStatus::Expired => tr!("git.sig.expired"),
		SignatureStatus::ExpiredKey => tr!("git.sig.expired_key"),
		SignatureStatus::RevokedKey => tr!("git.sig.revoked_key"),
		SignatureStatus::CannotCheck => tr!("git.sig.cannot_check"),
		SignatureStatus::None => Cow::Borrowed(""),
	}
}

/// Localized trust explanation for a commit signature.
pub fn sig_detail(status: SignatureStatus) -> Cow<'static, str> {
	match status {
		SignatureStatus::Good => tr!("git.sig.verified_detail"),
		SignatureStatus::Bad => tr!("git.sig.bad_detail"),
		SignatureStatus::GoodUnknown => tr!("git.sig.unverified_detail"),
		SignatureStatus::Expired => tr!("git.sig.expired_detail"),
		SignatureStatus::ExpiredKey => tr!("git.sig.expired_key_detail"),
		SignatureStatus::RevokedKey => tr!("git.sig.revoked_key_detail"),
		SignatureStatus::CannotCheck => tr!("git.sig.cannot_check_detail"),
		SignatureStatus::None => Cow::Borrowed(""),
	}
}

/// Signature format label (`SSH` or `GPG`).
pub fn sig_scheme(sig: &Signature) -> &'static str {
	if sig.is_ssh() { "SSH" } else { "GPG" }
}

/// Opens the peek for commit `commit` of git block `id` under `row`, its
/// left edge near viewport `x`; false when the commit is not loaded.
///
/// Replaces any open peek or menu. Input outside it closes it via the top
/// layer light-dismiss policy.
pub fn open(app: &mut Tern, id: u64, commit: &str, row: NodeId, x: f32) -> bool {
	let _span = tracing::trace_span!("git_peek", id).entered();
	let Some(c) =
		super::repo(app, id).and_then(|r| r.snap.commits.iter().find(|c| c.id == commit).cloned())
	else {
		return false;
	};
	close(app);
	crate::view::menus::close(app);
	app.git.avatars.request(&app.session.repos, &c.email);
	let images = app.git.avatars.images();
	let body = app.ui.body();
	let pop = app.ui.create(Tag::Div);
	app.ui.append(body, pop);
	let mut subject = NodeId::default();
	let mut summary = NodeId::default();
	ui!(patch &mut app.ui, pop =>
		<layer class="pop gb-peek" role="dialog" tier={LayerTier::Popover} dismiss={None}
			aria-label={tr!("git.peek.commit_value", value = c.short())}>
			<div class="kpk-head">
				<span class="kpk-av">
					<AuthorAvatar name={c.author.clone()} email={c.email.clone()} class="lg" images={images}/>
				</span>
				<div class="kpk-who">
					<span class="nm">{c.author.clone()}</span>
					<span class="em">{c.email.clone()}</span>
				</div>
				<span class="kpk-date">{fmt::date(c.time)}</span>
			</div>
			<div ref={&mut subject} class="kpk-subj"/>
			if !c.summary.is_empty() {
				<div ref={&mut summary} class="kpk-sum"/>
			}
			if !c.refs.is_empty() {
				<div class="kpk-refs">
					for (i, (base, kind, text, icon)) in c.refs.iter()
						.map(|label| ref_label::describe(label, ref_label::Style::Peek)).enumerate(), key = i {
						<span class={format!("{base} {kind}")}><i:{icon}/><span class="nm">{text}</span></span>
					}
				</div>
			}
			<div class="kpk-foot">
				if let Some(sig) = c.signature.as_deref() {
					<button class={format!("git-sig {}", sig_tone(sig.status))}
						aria-label={sig_title(sig.status)}
						title={sig_title(sig.status)}
						on:click={{
							let sig = sig.clone();
							move |doc: &mut Document, ev: &mut Event| {
								ev.stop();
								let anchor = ev.current;
								let sig = sig.clone();
								crate::view::defer(doc, move |app| open_signature(app, anchor, &sig));
							}
						}}
						on:pointerenter={{
							let sig = sig.clone();
							move |doc: &mut Document, ev: &mut Event| {
								let anchor = ev.current;
								let sig = sig.clone();
								crate::view::defer_tracked(doc, move |app| hover_signature(app, anchor, sig));
							}
						}}
						on:pointerleave={|doc: &mut Document, ev: &mut Event| {
							let anchor = ev.current;
							crate::view::defer_tracked(doc, move |app| leave_signature(app, anchor));
						}}>
						<i:{sig_icon(sig.status)}/>
					</button>
				}
				<span class="kpk-sha">{c.id.clone()}</span>
				if c.local {
					<span class="kpk-local">{tr!("git.peek.not_pushed")}</span>
				}
			</div>
		</layer>
	);
	code::set_text(&mut app.ui, subject, &c.subject);
	if !c.summary.is_empty() {
		code::set_text(&mut app.ui, summary, &c.summary);
	}
	app.ui
		.attach_component_sheets(pop, "tn-git-peek", &[super::GRAPH, super::CODE]);
	app.git.peek.pop = Some(pop);
	app.ui.on_layer_dismiss(pop, move |doc| {
		crate::view::defer(doc, move |app| {
			if app.git.peek.pop == Some(pop) {
				close(app);
			}
		});
	});
	app.ui.after_layout(pop, move |doc| {
		place(doc, pop, row, x);
	});
	true
}

/// The phone's long press on commit `commit` of git block `id` (its row `row`
/// lifts).
///
/// It shows the peek card (author, date, subject, refs, push state and
/// the full SHA) over the commit's grouped actions
/// ([`super::pages::commit_actions`]). Tapping the card opens the commit's
/// page; the copy glyph copies the SHA.
pub fn open_phone(app: &mut Tern, id: u64, commit: &str, row: NodeId) {
	let Some(c) =
		super::repo(app, id).and_then(|r| r.snap.commits.iter().find(|c| c.id == commit).cloned())
	else {
		return;
	};
	close(app);
	app.ui.add_class(row, "gp-lift");
	let groups = super::pages::commit_actions(app, id, commit);
	let card: super::pages::Card = Box::new(move |app: &mut Tern, stack: NodeId| {
		app.git.avatars.request(&app.session.repos, &c.email);
		let images = app.git.avatars.images();
		let card_node = app.ui.create(Tag::Div);
		app.ui.append(stack, card_node);
		let mut copy_btn = None;
		let mut subject = NodeId::default();
		ui!(patch &mut app.ui, card_node =>
			<div class="gp-peek tp-press" role="button" tabindex="0"
				aria-label={tr!("git.peek.open_commit_value", value = c.short())}>
				<div class="kpk-head">
					<span class="kpk-av">
						<AuthorAvatar name={c.author.clone()} email={c.email.clone()} class="lg" images={images}/>
					</span>
					<div class="kpk-who">
						<span class="nm">{c.author.clone()}</span>
						<span class="em">{c.email.clone()}</span>
					</div>
					<span class="kpk-date">{fmt::short_date(c.time, fmt::now())}</span>
				</div>
				<div ref={&mut subject} class="kpk-subj"/>
				if !c.refs.is_empty() || c.local {
					<div class="kpk-refs">
						for (i, (base, kind, text, icon)) in c.refs.iter()
							.map(|label| ref_label::describe(label, ref_label::Style::Peek)).enumerate(), key = i {
							<span class={format!("{base} {kind}")}><i:{icon}/><span class="nm">{text}</span></span>
						}
						if c.local {
							<span class="kpk-local"><i:push/>{tr!("git.peek.not_pushed")}</span>
						}
					</div>
				}
				<div class="kpk-foot">
					<span class="kpk-sha">{c.id.clone()}</span>
					<button ref={&mut copy_btn} class="gp-copy-sha" aria-label={tr!("git.peek.copy_sha")} title={tr!("git.peek.copy_sha")}><i:copy/></button>
				</div>
			</div>
		);
		code::set_text(&mut app.ui, subject, &c.subject);
		let sha = c.id.clone();
		if let Some(copy) = copy_btn {
			app.ui.on(copy, EventKind::Click, move |doc, ev| {
				ev.stop();
				let sha = sha.clone();
				crate::view::defer(doc, move |app| {
					super::menus::copy(app, &sha);
					crate::view::touch::haptic(app, crate::view::touch::Haptic::Success);
				});
			});
		}
		let to = c.id.clone();
		app.ui.on(card_node, EventKind::Click, move |doc, _| {
			let to = to.clone();
			crate::view::defer(doc, move |app| {
				super::pages::close_layer(app);
				super::with_repo(app, id, |repo, _| repo.select_commit(&to, false, false));
				app.render();
			});
		});
	});
	crate::view::touch::haptic(app, crate::view::touch::Haptic::Medium);
	super::pages::menu(app, super::pages::Anchor::Peek, Some(card), groups);
	// The row settles back once the menu is up (it lifted under the finger).
	app.ui
		.after_for(row, 250.0, move |doc| doc.remove_class(row, "gp-lift"));
}

/// Positions `pop` under `row` (above it when there is no room below),
/// starting at `x`, kept on screen. Runs after layout via
/// [`Document::after_layout`].
fn place(doc: &mut Document, pop: NodeId, row: NodeId, x: f32) {
	if !doc.contains(pop) || !doc.contains(row) {
		return;
	}
	let anchor = doc.rect_now(row).raw();
	let size = doc.box_size(pop);
	let (w, h) = (size.w, size.h);
	let (vw, vh) = (doc.viewport.w, doc.viewport.h);
	let left = (x - 24.0).min(vw - w - EDGE).max(EDGE);
	let below = anchor.y + anchor.h + GAP;
	let top = if below + h > vh - EDGE {
		(anchor.y - GAP - h).max(EDGE)
	} else {
		below
	};
	doc.toggle_class(pop, "above", top < anchor.y);
	// Window px, in the card's zoomed px (`--tn-zoom`).
	let z = doc.zoom_of(pop);
	doc.style(pop)
		.set(P::Left, z.local(left))
		.set(P::Top, z.local(top));
}

/// Positions `pop` relative to `anchor` (below it, or above when there is no
/// room below), aligned horizontally to `anchor`'s left edge and kept inside
/// the viewport.
fn place_anchor(doc: &mut Document, pop: NodeId, anchor: NodeId) {
	if !doc.contains(pop) || !doc.contains(anchor) {
		return;
	}
	let rect = doc.rect_now(anchor).raw();
	let size = doc.box_size(pop);
	let (w, h) = (size.w, size.h);
	let (vw, vh) = (doc.viewport.w, doc.viewport.h);
	let left = rect.x.min(vw - w - EDGE).max(EDGE);
	let below = rect.y + rect.h + GAP;
	let top = if below + h > vh - EDGE {
		(rect.y - GAP - h).max(EDGE)
	} else {
		below
	};
	doc.toggle_class(pop, "above", top < rect.y);
	let z = doc.zoom_of(pop);
	doc.style(pop)
		.set(P::Left, z.local(left))
		.set(P::Top, z.local(top));
}

// ------------------------------------------------------- signature popover

/// Opens (or toggles closed if already pinned on `anchor`) the frosted-glass
/// Signature Details Popover for `sig`.
pub fn open_signature(app: &mut Tern, anchor: NodeId, sig: &Signature) {
	cancel_sig_wait(app);
	if app
		.git
		.peek
		.sig
		.is_some_and(|open| open.anchor == anchor && open.pinned && app.ui.contains(open.pop))
	{
		close_signature(app);
		return;
	}
	mount_signature(app, anchor, sig, true);
}

/// Schedules opening the Signature Details Popover after hover intent.
pub fn hover_signature(app: &mut Tern, anchor: NodeId, sig: Signature) {
	if crate::view::phone::on(app) {
		return;
	}
	cancel_sig_wait(app);
	if let Some(open) = &mut app.git.peek.sig
		&& open.anchor == anchor
		&& app.ui.contains(open.pop)
	{
		if let Some(timer) = open.leave.take() {
			let pop = open.pop;
			app.ui.cancel_timer_for(pop, timer);
		}
		return;
	}
	if app.git.peek.sig.is_some_and(|open| open.pinned) {
		return;
	}
	let entered_at = app.ui.now;
	let timer = app.ui.after_for(anchor, SIG_HOVER_DELAY_MS, move |doc| {
		let sig = sig.clone();
		crate::view::defer_tracked(doc, move |app| {
			let matches =
				app.git.peek.sig_wait.is_some_and(|w| {
					w.owner == anchor && (w.entered_at - entered_at).abs() < f64::EPSILON
				});
			if !matches {
				return;
			}
			let ready = app.ui.now - entered_at >= SIG_HOVER_DELAY_MS - 1.0;
			app.git.peek.sig_wait = None;
			if ready && app.ui.contains(anchor) {
				mount_signature(app, anchor, &sig, false);
			}
		});
	});
	app.git.peek.sig_wait = Some(PendingHover { owner: anchor, timer, entered_at });
}

/// Pointer left the signature badge `anchor`: cancels pending hover or starts
/// the grace close timer for an unpinned signature popover.
pub fn leave_signature(app: &mut Tern, anchor: NodeId) {
	if app.git.peek.sig_wait.is_some_and(|w| w.owner == anchor) {
		cancel_sig_wait(app);
	}
	if app
		.git
		.peek
		.sig
		.is_some_and(|open| open.anchor == anchor && !open.pinned)
	{
		schedule_sig_leave(app);
	}
}

fn cancel_sig_wait(app: &mut Tern) {
	if let Some(wait) = app.git.peek.sig_wait.take() {
		app.ui.cancel_timer_for(wait.owner, wait.timer);
	}
}

fn schedule_sig_leave(app: &mut Tern) {
	let Some(open) = &mut app.git.peek.sig else {
		return;
	};
	if open.pinned || open.leave.is_some() {
		return;
	}
	let pop = open.pop;
	let timer = app.ui.after_for(pop, LEAVE_MS, move |doc| {
		crate::view::defer_tracked(doc, move |app| {
			if app.git.peek.sig.is_some_and(|o| o.pop == pop && !o.pinned) {
				close_signature(app);
			}
		});
	});
	if let Some(open) = &mut app.git.peek.sig
		&& open.pop == pop
	{
		open.leave = Some(timer);
	}
}

fn stay_signature(app: &mut Tern, pop: NodeId) {
	if let Some(open) = &mut app.git.peek.sig
		&& open.pop == pop
		&& let Some(timer) = open.leave.take()
	{
		app.ui.cancel_timer_for(pop, timer);
	}
}

fn mount_signature(app: &mut Tern, anchor: NodeId, sig: &Signature, pinned: bool) {
	close_signature(app);
	close_hover(app);
	let body = app.ui.body();
	let pop = app.ui.create(Tag::Div);
	app.ui.append(body, pop);
	let tone = sig_tone(sig.status);
	let title = sig_title(sig.status);
	let detail = sig_detail(sig.status);
	let scheme = sig_scheme(sig);
	let show_signer = !sig.signer.is_empty();
	let show_key_id = !sig.key_id.is_empty() && sig.key_id != sig.fingerprint;
	let show_fp = !sig.fingerprint.is_empty();
	let has_meta = show_signer || show_key_id || show_fp;
	let fp_copy = sig.fingerprint.clone();
	let tier = if pinned {
		LayerTier::Popover
	} else {
		LayerTier::Tooltip
	};
	let dismiss = pinned.then_some(anchor);
	ui!(patch &mut app.ui, pop =>
		<layer class="pop gb-sig-pop" role="dialog" tier={tier} dismiss={dismiss}
			aria-label={title.clone()}
			on:pointerenter={move |doc: &mut Document, _| {
				crate::view::defer_tracked(doc, move |app| stay_signature(app, pop));
			}}
			on:pointerleave={move |doc: &mut Document, _| {
				crate::view::defer_tracked(doc, move |app| {
					if app.git.peek.sig.is_some_and(|o| o.pop == pop && !o.pinned) {
						schedule_sig_leave(app);
					}
				});
			}}>
			<div class="ksig-head">
				<span class={format!("ksig-ic {tone}")}><i:{sig_icon(sig.status)}/></span>
				<span class="ksig-title">{title}</span>
				<span class="ksig-scheme">{scheme}</span>
			</div>
			<div class="ksig-desc">{detail}</div>
			if has_meta {
				<div class="ksig-rows">
					if show_signer {
						<div class="ksig-row">
							<span class="k">{tr!("git.sig.signer")}</span>
							<span class="v">{sig.signer.clone()}</span>
						</div>
					}
					if show_key_id {
						<div class="ksig-row">
							<span class="k">{tr!("git.sig.key_id")}</span>
							<span class="v">{sig.key_id.clone()}</span>
						</div>
					}
					if show_fp {
						<div class="ksig-row">
							<span class="k">{tr!("git.sig.fingerprint")}</span>
							<span class="v fp">{sig.fingerprint.clone()}</span>
							<button class="ksig-copy" aria-label={tr!("git.sig.copy_fingerprint")}
								title={tr!("git.sig.copy_fingerprint")}
								on:click={move |doc: &mut Document, ev: &mut Event| {
									ev.stop();
									let text = fp_copy.clone();
									crate::view::defer(doc, move |app| menus::copy(app, &text));
								}}>
								<i:copy/>
							</button>
						</div>
					}
				</div>
			}
		</layer>
	);
	app.ui
		.attach_component_sheets(pop, "tn-git-sig", &[super::GRAPH]);
	if app.ui.contains(anchor) {
		HoverWatch::<NodeId>::suppress_tooltip(&mut app.ui, anchor, true);
	}
	app.git.peek.sig = Some(OpenPopover { pop, anchor, pinned, leave: None });
	app.ui.on_layer_dismiss(pop, move |doc| {
		crate::view::defer(doc, move |app| {
			if app.git.peek.sig.is_some_and(|o| o.pop == pop) {
				close_signature(app);
			}
		});
	});
	app.ui.after_layout(pop, move |doc| {
		place_anchor(doc, pop, anchor);
	});
}

/// Closes the Signature Details Popover; returns whether it was open.
pub fn close_signature(app: &mut Tern) -> bool {
	cancel_sig_wait(app);
	match app.git.peek.sig.take() {
		Some(open) => {
			if let Some(timer) = open.leave {
				app.ui.cancel_timer_for(open.pop, timer);
			}
			HoverWatch::<NodeId>::suppress_tooltip(&mut app.ui, open.anchor, false);
			if app.ui.contains(open.pop) {
				app.ui.hide_top_layer(open.pop);
				app.ui.remove(open.pop);
				true
			} else {
				false
			}
		},
		None => false,
	}
}

// ----------------------------------------------- passive commit hover card

/// Schedules a passive glass Commit Hover Card anchored to `anchor` for a
/// commit in git block `id`'s loaded snapshot.
pub fn hover_commit_repo(app: &mut Tern, id: u64, sha: &str, anchor: NodeId) {
	if crate::view::phone::on(app) || sha.is_empty() {
		return;
	}
	let Some(commit) = super::repo(app, id).and_then(|r| {
		r.snap
			.commits
			.iter()
			.find(|c| c.id == sha || c.id.starts_with(sha))
			.map(HoverCommit::from_commit)
	}) else {
		return;
	};
	hover_commit(app, anchor, commit);
}

/// Schedules a passive glass Commit Hover Card anchored to `anchor` after the
/// hover-intent delay (`HOVER_DELAY_MS` on `ui.now`).
pub fn hover_commit(app: &mut Tern, anchor: NodeId, commit: HoverCommit) {
	if crate::view::phone::on(app) {
		return;
	}
	cancel_hover_wait(app);
	if let Some(open) = &mut app.git.peek.hover
		&& open.anchor == anchor
		&& app.ui.contains(open.pop)
	{
		if let Some(timer) = open.leave.take() {
			let pop = open.pop;
			app.ui.cancel_timer_for(pop, timer);
		}
		return;
	}
	if app.git.peek.pop.is_some() {
		return;
	}
	let entered_at = app.ui.now;
	let timer = app.ui.after_for(anchor, HOVER_DELAY_MS, move |doc| {
		let commit = commit.clone();
		crate::view::defer_tracked(doc, move |app| {
			let matches =
				app.git.peek.hover_wait.is_some_and(|w| {
					w.owner == anchor && (w.entered_at - entered_at).abs() < f64::EPSILON
				});
			if !matches {
				return;
			}
			let ready = app.ui.now - entered_at >= HOVER_DELAY_MS - 1.0;
			app.git.peek.hover_wait = None;
			if ready && app.ui.contains(anchor) && app.git.peek.pop.is_none() {
				mount_hover(app, anchor, &commit);
			}
		});
	});
	app.git.peek.hover_wait = Some(PendingHover { owner: anchor, timer, entered_at });
}

/// Pointer left the commit hover target `anchor`.
pub fn leave_hover(app: &mut Tern, anchor: NodeId) {
	if app.git.peek.hover_wait.is_some_and(|w| w.owner == anchor) {
		cancel_hover_wait(app);
	}
	if app.git.peek.hover.is_some_and(|open| open.anchor == anchor) {
		schedule_hover_leave(app);
	}
}

fn cancel_hover_wait(app: &mut Tern) {
	if let Some(wait) = app.git.peek.hover_wait.take() {
		app.ui.cancel_timer_for(wait.owner, wait.timer);
	}
}

fn schedule_hover_leave(app: &mut Tern) {
	let Some(open) = &mut app.git.peek.hover else {
		return;
	};
	if open.leave.is_some() {
		return;
	}
	let pop = open.pop;
	let timer = app.ui.after_for(pop, LEAVE_MS, move |doc| {
		crate::view::defer_tracked(doc, move |app| {
			if app.git.peek.hover.is_some_and(|o| o.pop == pop) {
				close_hover(app);
			}
		});
	});
	if let Some(open) = &mut app.git.peek.hover
		&& open.pop == pop
	{
		open.leave = Some(timer);
	}
}

fn stay_hover(app: &mut Tern, pop: NodeId) {
	if let Some(open) = &mut app.git.peek.hover
		&& open.pop == pop
		&& let Some(timer) = open.leave.take()
	{
		app.ui.cancel_timer_for(pop, timer);
	}
}

fn mount_hover(app: &mut Tern, anchor: NodeId, c: &HoverCommit) {
	close_hover(app);
	if !c.email.is_empty() {
		app.git.avatars.request(&app.session.repos, &c.email);
	}
	let images = app.git.avatars.images();
	let when = c
		.ago
		.clone()
		.unwrap_or_else(|| stencil_time::ago(fmt::now(), c.time, stencil_time::Format::COMPACT));
	let short_sha = short(&c.sha).to_owned();
	let body = app.ui.body();
	let pop = app.ui.create(Tag::Div);
	app.ui.append(body, pop);
	let mut subject = NodeId::default();
	ui!(patch &mut app.ui, pop =>
		<layer class="pop gb-hover" role="tooltip" tier={LayerTier::Tooltip} dismiss={None}
			on:pointerenter={move |doc: &mut Document, _| {
				crate::view::defer_tracked(doc, move |app| stay_hover(app, pop));
			}}
			on:pointerleave={move |doc: &mut Document, _| {
				crate::view::defer_tracked(doc, move |app| {
					if app.git.peek.hover.is_some_and(|o| o.pop == pop) {
						schedule_hover_leave(app);
					}
				});
			}}>
			<div ref={&mut subject} class="khv-subj"/>
			<div class="khv-meta">
				<AuthorAvatar name={c.author.clone()} email={c.email.clone()} class="sm" images={images}/>
				<span class="khv-author">{c.author.clone()}</span>
				if !when.is_empty() {
					<span class="khv-dot">"·"</span>
					<span class="khv-when">{when}</span>
				}
				<span class="khv-end">
					if let Some(sig) = &c.signature {
						<span class={format!("git-sig sm {}", sig_tone(sig.status))}>
							<i:{sig_icon(sig.status)}/>
						</span>
					}
					<span class="khv-sha">{short_sha}</span>
				</span>
			</div>
		</layer>
	);
	code::set_text(&mut app.ui, subject, &c.subject);
	app.ui
		.attach_component_sheets(pop, "tn-git-hover", &[super::GRAPH, super::CODE]);
	app.git.peek.hover = Some(OpenPopover { pop, anchor, pinned: false, leave: None });
	app.ui.on_layer_dismiss(pop, move |doc| {
		crate::view::defer_tracked(doc, move |app| {
			if app.git.peek.hover.is_some_and(|o| o.pop == pop) {
				close_hover(app);
			}
		});
	});
	app.ui.after_layout(pop, move |doc| {
		place_anchor(doc, pop, anchor);
	});
}

/// Closes the passive Commit Hover Card; returns whether it was open.
pub fn close_hover(app: &mut Tern) -> bool {
	cancel_hover_wait(app);
	match app.git.peek.hover.take() {
		Some(open) => {
			if let Some(timer) = open.leave {
				app.ui.cancel_timer_for(open.pop, timer);
			}
			if app.ui.contains(open.pop) {
				app.ui.hide_top_layer(open.pop);
				app.ui.remove(open.pop);
				true
			} else {
				false
			}
		},
		None => false,
	}
}

/// Whether `anchor` is no longer attached to `<body>` or lies inside `subtree`.
fn is_stale_anchor(doc: &Document, anchor: NodeId, subtree: Option<NodeId>) -> bool {
	let body = doc.body();
	let mut attached = false;
	for node in doc.inclusive_ancestors(anchor) {
		if Some(node) == subtree {
			return true;
		}
		if node == body {
			attached = true;
		}
	}
	!attached
}

/// Closes any open signature or hover popover (and cancels pending hover
/// timers) whose anchor is detached from the document or lies inside
/// `subtree` (when `Some`).
pub fn close_if_detached_or_under(app: &mut Tern, subtree: Option<NodeId>) {
	if app
		.git
		.peek
		.sig
		.is_some_and(|o| is_stale_anchor(&app.ui, o.anchor, subtree))
	{
		close_signature(app);
	} else if app
		.git
		.peek
		.sig_wait
		.is_some_and(|w| is_stale_anchor(&app.ui, w.owner, subtree))
	{
		cancel_sig_wait(app);
	}
	if app
		.git
		.peek
		.hover
		.is_some_and(|o| is_stale_anchor(&app.ui, o.anchor, subtree))
	{
		close_hover(app);
	} else if app
		.git
		.peek
		.hover_wait
		.is_some_and(|w| is_stale_anchor(&app.ui, w.owner, subtree))
	{
		cancel_hover_wait(app);
	}
}

/// Closes any open signature or hover popover (and cancels pending hover
/// timers) whose anchor was detached or removed from the document.
pub fn close_detached(app: &mut Tern) {
	close_if_detached_or_under(app, None);
}

/// Closes the peek (and any signature or hover popover); returns whether any
/// was open.
pub fn close(app: &mut Tern) -> bool {
	let sig = close_signature(app);
	let hover = close_hover(app);
	let peek = match app.git.peek.pop.take() {
		Some(pop) if app.ui.contains(pop) => {
			app.ui.hide_top_layer(pop);
			app.ui.remove(pop);
			true
		},
		_ => false,
	};
	peek || sig || hover
}

/// The open peek.
pub const fn root(app: &Tern) -> Option<NodeId> {
	app.git.peek.pop
}
