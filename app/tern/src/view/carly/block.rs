//! Carly blocks: the conversation with Carly as a chat, in Messages' shape.
//!
//! A Carly block (palette New Carly block) shows the window's whole
//! conversation with Carly ([`super::Carly`]'s turns): what omp kept from
//! before this window, asked for the first time a Carly block shows
//! ([`tern_carly::Agent::history`]), then every exchange since, asked
//! here or in the pill. Questions are blue bubbles on the right, her answers
//! gray ones on the left; only the last bubble of a run from one side has a
//! tail, a time heads exchanges more than [`GAP`] after the one before, and
//! while she works a typing bubble waits for her answer. What Tern adds
//! around the conversation is folded away: her tool calls under one line
//! above her answer (the pill's steps), what Tern sent with a question
//! behind the ⓘ beside it, background runs that found nothing (heartbeats,
//! memory saves) as one quiet centered line. No directory, model or usage
//! shows anywhere, and the block names no place for the window's chrome.
//!
//! Its field asks her as the pill's does (↵, `/new`, pasted attachments,
//! [`super::attach`], Space held to dictate, [`super::dictate`]), about the
//! window rather than one block. Its button is
//! the waveform while the field is empty and she is idle (her voice, which
//! she answers here too; while it is on, its bars follow the sound), send
//! once it holds text, stop while she works. Her contact card and the field
//! float on glass over the transcript, which scrolls under them.
//!
//! ```text
//! div.tn-cy-block
//!   div.cb-link            why a hosted Carly is out of reach, Use here
//!   div.cb-log[role=log]   scrolls; follows its end while it shows the end
//!     div.cb-past          earlier messages loading, or why they didn't
//!     div.cb-list          one div.cb-turn per turn: time, quiet line,
//!                          question side, answer side (steps, bubble,
//!                          typing, error)
//!     div.cb-notice        a problem (omp missing, the voice failed)
//!   div.cb-who             Carly, as a conversation's contact card
//!   div.cb-bar             the field and its button
//! ```

use std::{borrow::Cow, rc::Rc};

use jiff::{SignedDuration, Timestamp, Zoned};
use serde_json::{Value, json};
use stencil_kit::{Chip, Composer, Empty, EmptySkin};
use stencil_ui::{Document, EventKind, NodeId, RetainedComponent, Tag, ui};
use tern_carly::prompt::MentionKind;
use tern_icons::Icon;

use super::{Carly, FoldSteps, Kind, Past, Reply, StepsList, StepsProps, Turn, attach};
use crate::view::{Tern, block::Factory, read::Caps};

/// The Carly block's stage registration: each render brings its view up to
/// the conversation ([`refresh`]).
pub(in crate::view) static FACTORY: Factory = Factory {
	accepts: |_, pane| pane.is_carly(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(Icon::Message, "carly");
		Box::new(mount(cx.ui, cx.slots.body, cx.pane.id))
	},
	sync:    Some(|app, id| {
		ask_past(app);
		refresh(app, id);
	}),
	detach:  None,
	focus:   Some(|app, id| {
		crate::view::block::take_keys(app, id, CarlyView::holds_focus, CarlyView::focus);
	}),
	fit:     Some(fit),
	head:    None,
	phone:   None,
};

/// The class of a Carly block's field ([`super::attach`] pastes into it).
pub const INPUT: &str = "cb-input";

/// Exchanges further apart than this get a time between them.
const GAP: SignedDuration = SignedDuration::from_mins(15);

/// Messages' tail under a bubble's right corner, in an 18×12 box whose top
/// 6px overlap the bubble ([`mount_tail`]; her side mirrors it).
const TAIL: &str = "M1.5 0H10.2V7.4C10.2 9.2 11 10.4 12.2 11.2 9.2 10.9 5 6.8 1.5 6Z";

/// One Carly block's view (a stage pane body).
pub struct CarlyView {
	/// `.tn-cy-block` ([`CarlyBlockPane`] root).
	root:   NodeId,
	/// Whether initial turns were already present on first sync (suppresses
	/// `.arrive`).
	seeded: bool,
	/// The transcript follows its end: it shows the end, or the user just
	/// asked.
	follow: bool,
}

/// What the field's button is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Button {
	/// The microphone (pressed while the voice is on).
	#[default]
	Mic,
	/// Send what the field holds.
	Send,
	/// Stop her.
	Stop,
}

/// View model for one attachment chip on a turn.
#[derive(Clone, PartialEq, Eq)]
struct MentionProps {
	n:     u32,
	icon:  Icon,
	label: String,
	title: String,
}

/// View model for one turn in [`CarlyBlockPane`].
#[derive(Clone, PartialEq, Eq)]
struct TurnProps {
	id:           u64,
	arrive:       bool,
	quiet:        bool,
	folded:       bool,
	time:         Option<String>,
	quiet_label:  String,
	quiet_open:   bool,
	quiet_member: bool,
	asks:         bool,
	asked:        String,
	live_spoken:  bool,
	has_context:  bool,
	context:      String,
	revealed:     bool,
	mentions:     Vec<MentionProps>,
	meta:         Option<Cow<'static, str>>,
	out_tail:     bool,
	inc_visible:  bool,
	alert_head:   Option<String>,
	steps:        StepsProps,
	answer:       Rc<String>,
	in_tail:      bool,
	typing:       bool,
	error:        Option<String>,
}

/// Actions emitted by [`TurnItem`] and [`CarlyBlockPane`].
#[derive(Clone)]
enum BlockAction {
	UseHere,
	ToggleVoice,
	Submit,
	Stop,
	Toggle(u64, Fold),
	Poll,
}

/// Retained state of [`TurnItem`].
struct TurnState {
	props:  Rc<TurnProps>,
	arrive: bool,
}

/// Retained component for one turn in a Carly block's transcript.
struct TurnItem;

impl RetainedComponent for TurnItem {
	type Action = BlockAction;
	type Props<'a> = Rc<TurnProps>;
	type State = TurnState;

	fn mount(doc: &mut Document, parent: NodeId, props: Rc<TurnProps>) -> (NodeId, TurnState) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, TurnState { arrive: props.arrive, props })
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut TurnState, props: Rc<TurnProps>) {
		state.arrive = false;
		state.props = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut TurnState) {
		let p = &state.props;
		ui!(patch doc, root =>
			<div class="cb-turn" class:quiet={p.quiet} class:arrive={state.arrive} hidden={p.folded}>
				<div class="cb-time" hidden={p.time.is_none()}>
					{p.time.as_deref().unwrap_or("")}
				</div>
				<button class="cb-quiet" class:member={p.quiet_member}
					aria-expanded={if p.quiet_open { "true" } else { "false" }}
					hidden={!p.quiet}
					on:click={BlockAction::Toggle(p.id, Fold::Steps)}>
					<span class="lbl">{p.quiet_label.as_str()}</span>
					<span class="chev" aria-hidden="true"><i:chev/></span>
				</button>
				<div class="cb-side out" hidden={!p.asks}>
					<div class="cb-row">
						<button class="cb-info" class:on={p.revealed}
							title={stencil_i18n::tr!("files_carly.carly_block.what_tern_sent_with_it")}
							aria-label={stencil_i18n::tr!("files_carly.carly_block.show_what_tern_sent_with_it")}
							aria-expanded={if p.revealed { "true" } else { "false" }}
							hidden={!p.has_context}
							on:click={BlockAction::Toggle(p.id, Fold::Context)}>
							<i:info/>
						</button>
						<div class="cb-bubble" class:live={p.live_spoken} class:tail={p.out_tail}>
							<span>{if p.asks { p.asked.as_str() } else { "" }}</span>
							<svg class="cb-tail" viewBox="0 0 18 12" aria-hidden="true">
								<path fill="currentColor" d={TAIL}/>
							</svg>
						</div>
					</div>
					<div class="cb-chips" hidden={p.mentions.is_empty()}>
						for m in &p.mentions, key = m.n {
							<Chip props={Chip::default()
								.class("cb-chip")
								.icon(m.icon)
								.label(m.label.clone())
								.title(m.title.clone())}/>
						}
					</div>
					<pre class="cb-context" hidden={!(p.has_context && p.revealed)}>
						{if p.has_context && p.revealed { p.context.as_str() } else { "" }}
					</pre>
					<div class="cb-meta" hidden={p.meta.is_none()}>
						{p.meta.as_deref().unwrap_or("")}
					</div>
				</div>
				<div class="cb-side in" hidden={!p.inc_visible}>
					<div class="cb-head" hidden={p.alert_head.is_none()}>
						<span class="cb-ic" aria-hidden="true"><i:bell/></span>
						<span>{p.alert_head.as_deref().unwrap_or("")}</span>
					</div>
					<StepsList props={p.steps.clone()}/>
					<div class="cb-bubble cb-reply" class:tail={p.in_tail}
						hidden={p.answer.is_empty() || p.quiet}>
						<svg class="cb-tail" viewBox="0 0 18 12" aria-hidden="true">
							<path fill="currentColor" d={TAIL}/>
						</svg>
						if !p.answer.is_empty() {
							<Reply props={(p.answer.as_str(), p.steps.done, false)}/>
						}
					</div>
					<div class="cb-bubble cb-typing" role="status"
						aria-label={stencil_i18n::tr!("files_carly.carly_block.carly_is_typing")}
						hidden={!p.typing}>
						<span/><span/><span/>
					</div>
					<div class="cb-error" hidden={p.error.is_none()}>
						if let Some(err) = &p.error {
							<i:warn/>{err.as_str()}
						}
					</div>
				</div>
			</div>
		);
	}
}

/// Inputs patched into [`CarlyBlockPane`].
#[derive(Clone, Default)]
struct BlockProps {
	past:      Option<String>,
	empty_on:  bool,
	notice:    Option<String>,
	link:      Option<(String, bool)>,
	button:    Button,
	/// She works ([`working`]): her avatar's orbits turn.
	working:   bool,
	voice:     bool,
	talks:     bool,
	dictation: Option<String>,
	turns:     Vec<Rc<TurnProps>>,
}

/// Retained state of [`CarlyBlockPane`].
struct BlockState {
	props:  BlockProps,
	log:    Option<NodeId>,
	editor: Option<NodeId>,
	mic:    Option<NodeId>,
}

/// Retained DOM component for a Carly block.
struct CarlyBlockPane;

pub(super) const CARLY_BLOCK: stencil_ui::Sheet =
	stencil_ui::sheet!("../../../styles/carly-block.css", effects);

impl RetainedComponent for CarlyBlockPane {
	type Action = BlockAction;
	type Props<'a> = BlockProps;
	type State = BlockState;

	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> =
		Some(("tn-carly-block", &super::CARLY));
	const SKINS: &'static [stencil_ui::Sheet] = &[CARLY_BLOCK];

	fn mount(doc: &mut Document, parent: NodeId, props: BlockProps) -> (NodeId, BlockState) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, BlockState { props, log: None, editor: None, mic: None })
	}

	fn patch(doc: &mut Document, _root: NodeId, state: &mut BlockState, props: BlockProps) {
		let input = super::composer_input(doc, state.editor.expect("block composer"));
		doc.set_attr(input, "disabled", props.link.is_some());
		state.props = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut BlockState) {
		let p = &state.props;
		let log_ref = &mut state.log;
		let editor_ref = &mut state.editor;
		let mic_ref = &mut state.mic;
		let (link_text, link_take) = p.link.clone().unwrap_or_default();
		let mic_title = if p.voice {
			stencil_i18n::tr!("files_carly.carly_block.stop_talking")
		} else {
			stencil_i18n::tr!("files_carly.carly_block.talk_to_carly")
		};

		ui!(patch doc, root =>
			<div class="tn-cy-block">
				<div class="cb-link" role="status" hidden={p.link.is_none()}>
					<span class="cb-link-t">{link_text}</span>
					<button class="btn sm cb-take" hidden={!link_take}
						on:click={BlockAction::UseHere}>
						{stencil_i18n::tr!("files_carly.carly_block.use_here")}
					</button>
				</div>
				<div ref={log_ref} class="cb-log" role="log" aria-live="polite"
					aria-label={stencil_i18n::tr!("files_carly.carly_block.conversation_with_carly")}>
					<div class="cb-past" hidden={p.past.is_none()}>
						{p.past.as_deref().unwrap_or("")}
					</div>
					if p.empty_on {
						<Empty props={Empty::default()
							.skin(EmptySkin { root: "cb-empty", ..Default::default() })
							.body(stencil_i18n::tr!(
								"files_carly.carly_block.ask_about_what_s_on_screen_or_have_her_open_read_and_ty"
							))}/>
					}
					<div class="cb-list">
						for turn in &p.turns, key = turn.id {
							<TurnItem props={turn.clone()}/>
						}
					</div>
					<div class="cb-notice" hidden={p.notice.is_none()}>
						{p.notice.as_deref().unwrap_or("")}
					</div>
				</div>
				<div class="cb-who">
					<span class="cb-avatar" class:working={p.working} aria-hidden="true">
						<span class="cy-blob a"/><span class="cy-blob b"/><span class="cy-blob c"/>
					</span>
					<div class="cb-tag">
						<div class="cb-name">{stencil_i18n::tr!("files_carly.carly_block.carly")}</div>
						<div class="cb-sub">{stencil_i18n::tr!("files_carly.carly_block.your_assistant_in_tern")}</div>
					</div>
				</div>
				<div class="cb-bar">
					<div class="cb-field">
						<div class="cb-editor">
							<Composer ref={editor_ref} props={super::composer(true)}/>
						</div>
						<button ref={mic_ref} class="cb-btn cb-mic"
							hidden={p.button != Button::Mic || !p.talks}
							title={mic_title.clone()}
							aria-label={stencil_i18n::tr!("files_carly.carly_block.talk_to_carly")}
							aria-pressed={if p.voice { "true" } else { "false" }}
							data-dictation={p.dictation.as_deref()}
							on:click={BlockAction::ToggleVoice}>
							<span class="cb-wave" aria-hidden="true"><span/><span/><span/><span/><span/></span>
						</button>
						<button class="cb-btn cb-send"
							hidden={p.button != Button::Send}
							title={stencil_i18n::tr!(
								"files_carly.carly_block.send",
								shortcut = crate::view::keymap::chord_label("enter")
							)}
							aria-label={stencil_i18n::tr!("files_carly.carly_block.send_2")}
							on:click={BlockAction::Submit}>
							<i:arrow-up/>
						</button>
						<button class="cb-btn cb-stop"
							hidden={p.button != Button::Stop}
							title={stencil_i18n::tr!("files_carly.carly_block.stop_carly")}
							aria-label={stencil_i18n::tr!("files_carly.carly_block.stop_carly")}
							on:click={BlockAction::Stop}>
							<span class="cb-square" aria-hidden="true"/>
						</button>
					</div>
				</div>
			</div>
		);
	}
}

/// Where a turn sits among its neighbors ([`lay`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Laid {
	/// The time heading it.
	time:     Option<String>,
	/// It heads a run of this many quiet turns (0: it heads none).
	run:      usize,
	/// It is a quiet turn folded into the run before it.
	folded:   bool,
	/// Its question's bubble ends a run from that side (tailed).
	out_tail: bool,
	/// Its answer's bubble ends a run from that side.
	in_tail:  bool,
}

/// A side of the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
	/// The user's.
	Out,
	/// Carly's.
	In,
}

impl CarlyView {
	fn pane<'a>(&self, doc: &'a Document) -> &'a BlockState {
		doc.component_state::<CarlyBlockPane>(self.root)
			.expect("mounted Carly pane")
	}

	fn input(&self, doc: &Document) -> NodeId {
		super::composer_input(doc, self.pane(doc).editor.expect("block composer"))
	}

	/// Whether keyboard focus is inside the block.
	pub fn holds_focus(&self, ui: &Document) -> bool {
		ui.focused()
			.is_some_and(|f| f == self.root || ui.ancestors(f).any(|a| a == self.root))
	}

	/// Gives the field keyboard focus.
	pub fn focus(&self, ui: &mut Document) {
		ui.focus(self.input(ui));
	}
}

/// Mounts Carly block `id`'s view into its pane `body`; the conversation
/// fills it on the next [`sync`].
fn mount(ui: &mut Document, body: NodeId, id: u64) -> CarlyView {
	let root = ui.mount_component::<CarlyBlockPane>(body, BlockProps::default());
	let view = CarlyView { root, seeded: false, follow: true };
	let pane = view.pane(ui);
	let log = pane.log.expect("block log");
	let editor = pane.editor.expect("block composer");
	super::bind_composer(ui, editor, Some(id));
	ui.on(log, EventKind::Scroll, move |doc, _| {
		// Only notes whether the log follows its end.
		crate::view::defer_tracked(doc, move |app| {
			if let Some(view) = app.stage.registered_mut::<CarlyView>(id)
				&& view.root == root
			{
				view.follow = app.ui.node(log).scroll[1] >= app.ui.max_scroll(log)[1] - 4.0;
			}
		});
	});
	ui.on_action::<BlockAction>(root, move |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| match action {
			BlockAction::UseHere => super::use_here(app),
			BlockAction::ToggleVoice => super::toggle_voice(app),
			BlockAction::Submit => submit(app, id),
			BlockAction::Stop => super::stop(app),
			BlockAction::Toggle(turn_id, what) => toggle(app, turn_id, what),
			BlockAction::Poll => super::poll(app),
		});
		true
	});
	ui.on_action::<FoldSteps>(root, |doc, FoldSteps(turn_id)| {
		let turn_id = *turn_id;
		crate::view::defer(doc, move |app| toggle(app, turn_id, Fold::Steps));
		true
	});
	super::links(ui, log, Some(id));
	view
}

/// Opens a Carly block beside the focused pane; its field takes the keys.
pub fn open(app: &mut Tern) {
	if !super::offered(app) {
		return;
	}
	tracing::debug!("carly block opening");
	// A hosted Carly another window holds comes here.
	super::take(app);
	app.session.new_carly();
	app.render();
}

/// Whether a Carly block shows in the current tab: it shows what Carly
/// says, so the pill need not peek or toast.
pub fn shows(app: &Tern) -> bool {
	app.session.tab().is_some_and(|t| {
		t.visible().into_iter().any(|id| {
			app.session
				.pane(id)
				.is_some_and(crate::session::Pane::is_carly)
		})
	})
}

/// Brings every Carly block's view up to the conversation; the first one
/// in sight asks omp for what it kept from before this window.
pub fn sync(app: &mut Tern) {
	if app.stage.registered_views::<CarlyView>().next().is_none() {
		return;
	}
	ask_past(app);
	let around = around(app);
	let now = stencil_time::clock::zoned();
	let Tern { ui, stage, carly, .. } = app;
	for view in stage.registered_views_mut::<CarlyView>() {
		sync_view(ui, view, carly, &around, &now);
	}
}

/// Asks omp, once a Carly block shows in the current tab, for what it kept
/// from before this window.
fn ask_past(app: &mut Tern) {
	// A hosted Carly is asked once this window holds her.
	let ready = app
		.carly
		.brain
		.as_ref()
		.and_then(super::brain::Brain::host)
		.is_none_or(super::brain::HostBrain::held);
	if app.carly.past == Past::Unasked && shows(app) && ready {
		let owner = app
			.stage
			.registered_views::<CarlyView>()
			.next()
			.map(|v| v.root);
		match &mut app.carly.brain {
			Some(brain) => {
				brain.history();
				app.carly.past = Past::Loading;
				// With nothing to load, the answer is ready already.
				if let Some(owner) = owner {
					app.ui.after_for(owner, 0.0, move |doc| {
						doc.emit(owner, BlockAction::Poll);
					});
				}
			},
			// Headless windows play it with `carly history`.
			None => app.carly.past = Past::Loaded,
		}
	}
}

/// What Carly blocks show of her beyond the conversation, now.
fn around(app: &Tern) -> Around {
	Around {
		working: working(app),
		link:    super::link(app).map(|n| (n.text(), n.offers_take())),
		talks:   super::thinks_here(app),
	}
}

/// What every Carly block shows of Carly beyond her conversation.
struct Around {
	/// She works ([`working`]).
	working: bool,
	/// A hosted Carly's link notice, and whether it offers **Use here**.
	link:    Option<(String, bool)>,
	/// The microphone is there (an in-process Carly).
	talks:   bool,
}

/// Whether she works: as the pill has it, or on a turn under way.
fn working(app: &Tern) -> bool {
	super::working(app) || app.carly.turns.iter().any(|t| t.started && !t.done)
}

/// Shows the voice's loudness `level` (0–1) on every Carly block's waveform
/// ([`super::show_level`]); only the button restyles, not the transcript.
pub fn show_level(app: &mut Tern, level: f32) {
	let Tern { ui, stage, .. } = app;
	for view in stage.registered_views_mut::<CarlyView>() {
		let mic = view.pane(ui).mic.expect("block microphone");
		ui.style(mic)
			.var("--cy-level", level)
			.var("--cy-mic-opacity", 0.35 + level * 0.65);
	}
}

/// Keeps block `id`'s transcript at its end once the frame is laid out,
/// while it follows.
///
/// Every frame, as its scroll range follows the heights of whatever the log
/// holds (streamed text, decoded images, notes shown and hidden) rather than
/// one box a size observer could watch; two reads per following block.
fn fit(app: &mut Tern, id: u64) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered::<CarlyView>(id).filter(|v| v.follow) else {
		return;
	};
	let log = view.pane(ui).log.expect("block log");
	let end = ui.max_scroll(log)[1];
	if ui.node(log).scroll[1] < end - 0.5 {
		ui.set_scroll(log, 0.0, end);
	}
}

/// What a Carly block shows, for `read_block`: the last `caps.rows`
/// exchanges, each as who said what.
pub fn read(app: &Tern, caps: &Caps) -> Value {
	let turns = &app.carly.turns;
	let more = turns.len().saturating_sub(caps.rows);
	let messages: Vec<Value> = turns[more..]
		.iter()
		.flat_map(|t| {
			let asked = asks(t).then(|| json!({ "from": "you", "text": t.asked }));
			let answered =
				(!t.answer().is_empty()).then(|| json!({ "from": "carly", "text": t.answer() }));
			asked.into_iter().chain(answered)
		})
		.collect();
	json!({ "title": crate::session::carly::TITLE, "messages": messages, "more": more })
}

/// Brings `view` up to `carly`'s conversation.
fn sync_view(ui: &mut Document, view: &mut CarlyView, carly: &Carly, around: &Around, now: &Zoned) {
	let turns = &carly.turns;
	let laid = lay(turns, now);
	let turn_props = turns
		.iter()
		.zip(laid)
		.map(|(turn, laid)| {
			let quiet_now = quiet(turn);
			let asks_now = asks(turn);
			let has_context = !turn.context.is_empty();
			let mentions = if asks_now {
				turn
					.mentions
					.iter()
					.map(|mention| {
						let (icon, label, title) = match mention.kind {
							MentionKind::Image => {
								(Icon::Image, format!("Image #{}", mention.n), String::new())
							},
							MentionKind::Text => {
								(Icon::Doc, format!("Pasted text #{}", mention.n), clip(&mention.body, 400))
							},
							MentionKind::File => {
								let name = std::path::Path::new(&mention.body).file_name().map_or_else(
									|| mention.body.clone(),
									|n| n.to_string_lossy().into_owned(),
								);
								(Icon::File, format!("{name} #{}", mention.n), mention.body.clone())
							},
						};
						MentionProps { n: mention.n, icon, label, title }
					})
					.collect()
			} else {
				Vec::new()
			};
			let meta = if asks_now {
				match turn.error.as_deref() {
					Some("Stopped") => Some(stencil_i18n::tr!("files_carly.carly_block.stopped")),
					_ if !turn.started && !turn.done => {
						Some(stencil_i18n::tr!("files_carly.carly_block.waiting"))
					},
					_ => None,
				}
			} else {
				None
			};
			let quiet_label = if quiet_now {
				let open = turn.unfolded;
				match (turn.kind, laid.run) {
					(_, n @ 2..) if !open => {
						stencil_i18n::tr!("files_carly.carly_block.n_background_runs", n = n)
					},
					(Kind::Flush, _) => {
						stencil_i18n::tr!("files_carly.carly_block.saved_what_matters_to_memory")
							.into_owned()
					},
					_ => format!("{} · nothing new", turn.asked),
				}
			} else {
				String::new()
			};
			let alert = matches!(turn.kind, Kind::Task | Kind::Alert) && !quiet_now;
			let answer = turn.answer();
			let error = turn.error.as_deref().filter(|e| *e != "Stopped");
			let inc_visible = if quiet_now {
				(turn.unfolded || laid.run == 0) && !turn.steps.is_empty()
			} else {
				alert || !turn.steps.is_empty() || !answer.is_empty() || typing(turn) || error.is_some()
			};
			Rc::new(TurnProps {
				id: turn.id,
				arrive: view.seeded && !turn.past,
				quiet: quiet_now,
				folded: laid.folded,
				time: laid.time,
				quiet_label,
				quiet_open: turn.unfolded,
				quiet_member: laid.run == 0,
				asks: asks_now,
				asked: turn.asked.clone(),
				live_spoken: turn.kind == Kind::Spoken && !turn.heard,
				has_context,
				context: if has_context && turn.revealed {
					turn.context.clone()
				} else {
					String::new()
				},
				revealed: turn.revealed,
				mentions,
				meta,
				out_tail: laid.out_tail,
				inc_visible,
				alert_head: alert.then(|| turn.asked.clone()),
				steps: StepsProps::from_turn(turn, turn.unfolded || quiet_now),
				answer: Rc::clone(turn.answer_source()),
				in_tail: laid.in_tail,
				typing: typing(turn),
				error: error.map(str::to_owned),
			})
		})
		.collect();

	view.seeded = true;
	let input = view.input(ui);
	let typed = !ui.input_value(input).trim().is_empty();
	let dictation = carly.dictation.phase(input).map(str::to_owned);
	let button = if dictation.is_some() {
		Button::Mic
	} else if typed {
		Button::Send
	} else if around.working && !carly.voice.on {
		Button::Stop
	} else {
		Button::Mic
	};
	let past = match &carly.past {
		Past::Loading => {
			Some(stencil_i18n::tr!("files_carly.carly_block.loading_earlier_messages").into_owned())
		},
		Past::Failed(why) => Some(stencil_i18n::tr!(
			"files_carly.carly_block.earlier_messages_didn_t_load_why",
			why = stencil_i18n::Arg::display(&why)
		)),
		Past::Unasked | Past::Loaded => None,
	};
	let empty_on = turns.is_empty() && !matches!(carly.past, Past::Unasked | Past::Loading);
	let props = BlockProps {
		past,
		empty_on,
		notice: carly.notice.clone(),
		link: around.link.clone(),
		button,
		working: around.working,
		voice: carly.voice.on,
		talks: around.talks,
		dictation,
		turns: turn_props,
	};
	ui.patch_component::<CarlyBlockPane>(view.root, props);
}

/// Where each of `turns` sits among its neighbors, `now` naming times: a
/// time over a turn more than [`GAP`] after the one before (and over the
/// first), quiet turns in a row folded into the first while it is folded
/// (however far apart: a run's later ones get no time), and a tail on each
/// bubble that ends a run from its side (a time or a quiet line ends a
/// run).
fn lay(turns: &[Turn], now: &Zoned) -> Vec<Laid> {
	let mut laid = vec![Laid::default(); turns.len()];
	let mut before: Option<Timestamp> = None;
	// The last bubble and its side, while a run goes on.
	let mut last: Option<(usize, Side)> = None;
	// The quiet run going on: its first turn.
	let mut run: Option<usize> = None;
	for (i, turn) in turns.iter().enumerate() {
		let time = turn
			.at
			.filter(|&at| before.is_none_or(|b| at.duration_since(b) > GAP))
			.map(|at| when(at, now));
		before = turn.at.or(before);
		if quiet(turn) {
			last = None;
			if let Some(head) = run {
				laid[head].run += 1;
				laid[i].folded = !turns[head].unfolded;
			} else {
				run = Some(i);
				laid[i].run = 1;
				laid[i].time = time;
			}
			continue;
		}
		run = None;
		if time.is_some() {
			laid[i].time = time;
			last = None;
		}
		let sides = [(asks(turn), Side::Out), (bubbles(turn), Side::In)];
		for side in sides
			.into_iter()
			.filter_map(|(on, side)| on.then_some(side))
		{
			if let Some((j, was)) = last.filter(|&(_, was)| was == side) {
				match was {
					Side::Out => laid[j].out_tail = false,
					Side::In => laid[j].in_tail = false,
				}
			}
			match side {
				Side::Out => laid[i].out_tail = true,
				Side::In => laid[i].in_tail = true,
			}
			last = Some((i, side));
		}
	}
	laid
}

/// When `at` was, as Messages heads a stretch of messages: `Today 15:12`,
/// `Yesterday 09:01`, `Tuesday 15:12` within the week, else
/// `Tue, 1 Sep at 15:12`.
fn when(at: Timestamp, now: &Zoned) -> String {
	let at = at.to_zoned(now.time_zone().clone());
	let days = now
		.date()
		.since(at.date())
		.map_or(i64::MAX, |s| i64::from(s.get_days()));
	match days {
		0 => stencil_i18n::tr!(
			"files_carly.carly_block.today_time",
			time = at.strftime("%H:%M").to_string()
		),
		1 => stencil_i18n::tr!(
			"files_carly.carly_block.yesterday_time",
			time = at.strftime("%H:%M").to_string()
		),
		2..=6 => at.strftime("%A %H:%M").to_string(),
		_ => at.strftime("%a, %-d %b at %H:%M").to_string(),
	}
}

/// Whether `turn` is a quiet line: a memory save, or a background run that
/// found nothing for the user.
fn quiet(turn: &Turn) -> bool {
	turn.kind == Kind::Flush
		|| (turn.kind == Kind::Task && turn.done && turn.reply.is_empty() && turn.error.is_none())
}

/// Whether `turn` has a question bubble: the user typed or said it.
fn asks(turn: &Turn) -> bool {
	matches!(turn.kind, Kind::Asked | Kind::Spoken) && !turn.asked.trim().is_empty()
}

/// Whether `turn` has an answer bubble: her answer, or her typing.
fn bubbles(turn: &Turn) -> bool {
	!quiet(turn) && (!turn.answer().is_empty() || typing(turn))
}

/// Whether she is still answering `turn` with nothing said yet.
fn typing(turn: &Turn) -> bool {
	turn.started && !turn.done && turn.answer().is_empty()
}

/// What a click in a turn folds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fold {
	/// Its steps (a quiet turn: its run).
	Steps,
	/// What Tern sent with its question.
	Context,
}

/// Folds or unfolds `what` of turn `id`, in every view.
fn toggle(app: &mut Tern, id: u64, what: Fold) {
	let Some(turn) = app.carly.turns.iter_mut().find(|t| t.id == id) else {
		return;
	};
	match what {
		Fold::Steps => turn.unfolded = !turn.unfolded,
		Fold::Context => turn.revealed = !turn.revealed,
	}
	super::sync(app);
}

/// The field changed: its button follows.
pub(super) fn refresh(app: &mut Tern, id: u64) {
	let around = around(app);
	let now = stencil_time::clock::zoned();
	let Tern { ui, stage, carly, .. } = app;
	if let Some(view) = stage.registered_mut::<CarlyView>(id) {
		sync_view(ui, view, carly, &around, &now);
	}
}

/// Asks what block `id`'s field holds with the attachments of its tokens,
/// about the window, and empties it; `/new` starts a new conversation.
pub(super) fn submit(app: &mut Tern, id: u64) {
	let Some(input) = app
		.stage
		.registered::<CarlyView>(id)
		.map(|v| v.input(&app.ui))
	else {
		return;
	};
	let (text, attached) = attach::take(app, input);
	let text = text.trim().to_owned();
	if text.is_empty() && attached.is_empty() {
		return;
	}
	app.ui.set_input_value(input, "");
	if text == "/new" {
		super::new_conversation(app);
		return;
	}
	if let Some(view) = app.stage.registered_mut::<CarlyView>(id) {
		view.follow = true;
	}
	super::send(app, text, attached, None);
}

/// `text` cut to `max` characters with an ellipsis.
fn clip(text: &str, max: usize) -> String {
	super::clip(text, max)
}

#[cfg(test)]
mod tests {
	use jiff::{civil::date, tz::TimeZone};

	use super::*;

	fn at(hour: i8, minute: i8) -> Timestamp {
		date(2026, 10, 7)
			.at(hour, minute, 0, 0)
			.to_zoned(TimeZone::UTC)
			.unwrap()
			.timestamp()
	}

	fn turn(kind: Kind, asked: &str, reply: &str, at: Timestamp) -> Turn {
		let mut turn = Turn::new(kind, asked.to_owned());
		turn.reply = reply.to_owned().into();
		turn.at = Some(at);
		turn.started = true;
		turn.done = true;
		turn
	}

	fn now() -> Zoned {
		date(2026, 10, 7)
			.at(18, 0, 0, 0)
			.to_zoned(TimeZone::UTC)
			.unwrap()
	}

	#[test]
	fn times_head_stretches_and_only_the_last_bubble_of_a_side_has_a_tail() {
		let turns = [
			turn(Kind::Asked, "hi", "Hello", at(9, 0)),
			// Asked again before she answered: two questions in a row.
			turn(Kind::Asked, "are you there", "", at(9, 1)),
			turn(Kind::Asked, "ok", "Yes", at(9, 2)),
			// A background result alone, more than the gap later.
			turn(Kind::Alert, "Build", "It failed", at(9, 40)),
		];
		let laid = lay(&turns, &now());
		let times: Vec<_> = laid.iter().map(|l| l.time.as_deref()).collect();
		assert_eq!(times, [Some("Today 09:00"), None, None, Some("Today 09:40")]);
		let tails: Vec<_> = laid.iter().map(|l| (l.out_tail, l.in_tail)).collect();
		assert_eq!(tails, [
			// A question follows her "Hello": it ends her run.
			(true, true),
			// The unanswered question runs on into the next one.
			(false, false),
			(true, true),
			// The alert follows a time: a run of its own.
			(false, true),
		]);
	}

	#[test]
	fn quiet_runs_fold_into_their_first_until_it_unfolds() {
		let mut turns = vec![
			turn(Kind::Task, "Heartbeat", "", at(10, 0)),
			turn(Kind::Flush, "Memory saved", "", at(10, 1)),
			turn(Kind::Task, "Heartbeat", "", at(10, 2)),
			turn(Kind::Asked, "hi", "Hello", at(10, 3)),
		];
		let laid = lay(&turns, &now());
		assert_eq!(laid.iter().map(|l| l.run).collect::<Vec<_>>(), [3, 0, 0, 0]);
		assert_eq!(laid.iter().map(|l| l.folded).collect::<Vec<_>>(), [false, true, true, false]);
		// A quiet line ends nothing on either side: the question still tails.
		assert!(laid[3].out_tail && laid[3].in_tail);
		turns[0].unfolded = true;
		let open = lay(&turns, &now());
		assert!(open.iter().all(|l| !l.folded));
	}

	#[test]
	fn a_task_with_something_to_say_is_no_quiet_line() {
		let mut turns = [turn(Kind::Task, "Heartbeat", "", at(10, 0))];
		assert!(quiet(&turns[0]));
		turns[0].reply = String::from("Disk is almost full").into();
		assert!(!quiet(&turns[0]) && bubbles(&turns[0]));
		turns[0].reply = Default::default();
		turns[0].error = Some(String::from("omp stopped answering"));
		assert!(!quiet(&turns[0]), "a failed run says so");
	}

	#[test]
	fn times_read_relative_to_today_then_as_dates() {
		let now = now();
		let day = |m: i8, d: i8| {
			date(2026, m, d)
				.at(15, 12, 0, 0)
				.to_zoned(TimeZone::UTC)
				.unwrap()
				.timestamp()
		};
		assert_eq!(when(day(10, 7), &now), "Today 15:12");
		assert_eq!(when(day(10, 6), &now), "Yesterday 15:12");
		assert_eq!(when(day(10, 1), &now), "Thursday 15:12");
		// A week back reads as a date.
		assert_eq!(when(day(9, 30), &now), "Wed, 30 Sep at 15:12");
	}
}
