//! Notifications that reach a phone while Tern is closed: the window's side
//! of [`crate::push`].
//!
//! Only the phone client does any of it; a desktop window has no push
//! service. Once a remote host is connected with Needs attention or Turn
//! finished on (when the phone also asks for permission to notify,
//! [`super::notices::asks_ahead`]), it registers with the system's push
//! service; the token comes back as an event ([`token`]). From then on the
//! window tells the push worker what it wants whenever that changes (the
//! token, the two settings, the gateway, the hosts and their connections:
//! [`sync`]), and the worker registers, mints and hands grants over off
//! this thread. The grants it holds come back ([`poll`]): their keys go to
//! the system layer that opens pushed payloads, and their ids map a pushed
//! notification's click back to its host ([`clicked`]).
//!
//! A click on a pushed notification (`<grant>.pane-<n>`, for a grant this
//! phone holds; any other id is ignored) opens that host's session on the
//! pane: at once when the host is attached, else after connecting to it.
//! That is all it does, whatever button the click names: a pushed
//! notification is whatever the push gateway sent, so it never answers an
//! approval, and the click keeps no button to pass on ([`Click`], [`open`]).
//! The app's phase goes to every attached host as its
//! presence ([`presence`]), so a host does not push what the user is
//! looking at.
//!
//! What a host pushes, the window does not post again: once a host
//! acknowledged its grant on the connection it is on now, its waits (and
//! its finished turns, when it pushes them) leave notifying to the host
//! ([`pushing`]), whose push arrives whatever state the app is in. Until
//! then, and for a host that takes no grant, [`super::notices`] posts as on
//! a desktop. Back in front, the pushed notification of the pane in sight
//! is removed, as a local one is; a host clears a waiting pane's itself
//! once the pane is answered.
//!
//! While a program on a connected host is under way and something would
//! notify, the app also asks the system to keep it running a while after it
//! leaves the screen ([`grace`]): iOS otherwise suspends it within a
//! fraction of a second, before it could post its own notification for an
//! agent that starts waiting just then.
//!
//! **Live activities** ([`live`]): with Live Activity on where the system
//! has them, each grant asks its host to post what its agents do, and the
//! tokens the system gives for that ([`live_token`]) go to the worker with
//! everything else that is wanted. While the app is away from the front
//! the window shows a host's surface itself and keeps it current; back in
//! front it ends them. A press on a surface's button ([`answered`]) is the
//! worker's to post to the gateway, attached to the host or not, and the
//! app asks the system to keep it running until the post ended. A tap on
//! the surface itself, where the system reports one as a notification's
//! (`<grant>.activity`), opens its host's session.
//!
//! A headless session registers (a scenario answers with `push-token`) and
//! shows its status, and talks to no gateway.

mod live;

use std::time::Duration;

use stencil_i18n::tr;
use stencil_window::system::{LiveActivityEnd, PushKey, PushToken};
use web_time::Instant;

use super::{
	Tern,
	notices::Pushes,
	reactive::{self, Change, Phase, Reaction},
	services::Capability,
};
use crate::{
	daemon::remote,
	push::{self, HostWant, Pressed, Pushing, Want, gateway, worker::Worker},
	session::{
		Pane, Session,
		hosts::{Host, HostId, HostState, host_of, native, tagged},
	},
	settings::agents::AgentSettings,
};

pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.stage.root();
	app.subscribe(owner, &[Capability::Push], poll);
	reactive::install::<View>(&mut app.ui, owner, ());
}

impl Reaction for View {
	type Props = ();

	const PHASE: Phase = Phase::Effects;

	fn react(app: &mut Tern, _: stencil_ui::NodeId, _: &(), _: Change) {
		sync(app);
	}
}

/// How long a click waits for its host to attach: one that attaches later
/// no longer takes the user anywhere.
const CLICK_WAIT: Duration = Duration::from_mins(1);

/// A remote host as the last [`Want`] had it.
#[derive(Debug, PartialEq, Eq)]
struct SeenHost {
	/// Its address.
	address: String,
	/// What the views call it.
	label:   String,
	/// Its connection's number while attached.
	conn:    Option<u64>,
}

/// What the last [`Want`] was made from: a new one goes out when any of it
/// changes.
#[derive(Debug)]
struct Seen {
	/// The gateway setting.
	gateway:  Option<String>,
	/// Needs attention.
	needs:    bool,
	/// Turn finished.
	turns:    bool,
	/// Live activities were asked for ([`live_asked`]).
	activity: bool,
	/// The window's remote hosts.
	hosts:    Vec<SeenHost>,
}

/// A click on a pushed notification that waits for its grant to be known
/// or its host to attach.
#[derive(Debug)]
struct Click {
	/// The notification's id.
	id:    String,
	/// The host was asked to connect for it.
	asked: bool,
	/// When it was made.
	since: Instant,
}

/// Whether notifications reach the phone while Tern is closed (Settings ›
/// Agents › Notifications says it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
	/// The system gave a push token: they do.
	On,
	/// Needs attention and Turn finished are both off.
	Off,
	/// The system has not answered yet (it asks the user first).
	Waiting,
	/// They cannot: what the system said, or what is wrong with the gateway
	/// set.
	Unavailable(String),
}

impl Status {
	/// The sentence the settings show.
	pub fn line(&self) -> String {
		match self {
			Self::On => tr!("stage.push.notifications_on").into_owned(),
			Self::Off => tr!("stage.push.notifications_off").into_owned(),
			Self::Waiting => tr!("stage.push.awaiting_permissions").into_owned(),
			Self::Unavailable(reason) => tr!("stage.push.unavailable", reason = reason),
		}
	}
}

/// The window's push state.
#[derive(Debug, Default)]
pub struct View {
	/// The push worker, once something was wanted of it.
	worker:  Option<Worker>,
	/// The worker could not start; not tried again.
	stopped: bool,
	/// The system was asked to register for push.
	asked:   bool,
	/// The system's answer: the token, or why there is none.
	token:   Option<Result<PushToken, String>>,
	/// The token, or one of a live surface, changed since the last
	/// [`Want`].
	fresh:   bool,
	/// What the last [`Want`] was made from.
	seen:    Option<Seen>,
	/// The last connection number handed out.
	conns:   u64,
	/// Whether the app is in front, once the system told a phase.
	active:  Option<bool>,
	/// The grants held (grant id, host address); `None` until the worker
	/// read them from the secret store.
	held:    Option<Vec<(String, String)>>,
	/// The hand-overs the hosts acknowledged, as the worker last said.
	pushing: Vec<Pushing>,
	/// The pane whose pushed notification was removed since the app last
	/// came to the front or the focus last moved.
	cleared: Option<u64>,
	/// A pushed notification's click still to follow.
	click:   Option<Click>,
	/// The held grants' keys, as the worker last said: what a surface the
	/// window shows itself is sealed with.
	keys:    Vec<PushKey>,
	/// The system's token that starts a live activity by push; `None`
	/// until it said, `Some(None)` once it has none.
	#[expect(
		clippy::option_option,
		reason = "three states: not said yet, said there is none, said this token"
	)]
	start:   Option<Option<String>>,
	/// The running live activities' update tokens the system told of, by
	/// grant; `None`: gone.
	tokens:  Vec<(String, Option<String>)>,
	/// Answers from a live surface's buttons the worker has not posted yet.
	posting: u32,
	/// The surfaces the window shows itself.
	live:    live::Live,
}

/// Whether notifications reach the phone while Tern is closed.
pub fn status(app: &Tern) -> Status {
	let settings = &app.session.settings;
	if !settings.agents.notify_needs_attention && !settings.agents.notify_turn_finished {
		return Status::Off;
	}
	if let Err(error) = gateway::origin(settings.push_gateway.as_deref()) {
		return Status::Unavailable(error.to_string());
	}
	match &app.push.token {
		Some(Ok(_)) => Status::On,
		Some(Err(reason)) => Status::Unavailable(reason.clone()),
		None => Status::Waiting,
	}
}

/// The system's answer to the registration, or a new token.
pub fn token(app: &mut Tern, token: &Result<PushToken, String>) {
	if let Err(reason) = token {
		tracing::warn!(%reason, "the system gave no push token");
	}
	if app.push.token.as_ref() == Some(token) {
		return;
	}
	app.push.token = Some(token.clone());
	app.push.fresh = true;
	app.render();
}

/// The system's token for a live activity, or that it is gone (`None`).
///
/// It is the update token of the one running for grant `grant`, or with
/// no grant the token that starts one by push. The gateway hears through the
/// worker, at once: the system may have started the app without a window
/// for the token alone, where nothing renders.
pub fn live_token(app: &mut Tern, grant: Option<&str>, token: Option<&str>) {
	let token = token.map(str::to_owned);
	match grant {
		None if app.push.start.as_ref() == Some(&token) => return,
		None => app.push.start = Some(token),
		Some(grant) => match app.push.tokens.iter_mut().find(|(of, _)| of == grant) {
			Some((_, known)) if *known == token => return,
			Some((_, known)) => *known = token,
			None => app.push.tokens.push((grant.to_owned(), token)),
		},
	}
	app.push.fresh = true;
	sync(app);
}

/// A press on a button of the live activity of grant `grant`: `answer` to
/// the approval `ask`.
///
/// The worker seals it and leaves it at the gateway for the host, whatever
/// the app's state: the system may have launched it in the background for
/// this press alone, with no host attached. The app asks to keep running
/// until the post ended ([`hold`]). A headless session posts nothing.
pub fn answered(app: &mut Tern, grant: &str, ask: &str, answer: &str) {
	if app.session.is_ephemeral() {
		return;
	}
	let Some(worker) = worker(app) else {
		return;
	};
	worker.answer(Pressed {
		grant:  grant.to_owned(),
		ask:    ask.to_owned(),
		answer: answer.to_owned(),
	});
	app.push.posting += 1;
	hold(app);
}

/// The app came to the front (`active`) or left it: every attached remote
/// host hears, once per change.
pub fn presence(app: &mut Tern, active: bool) {
	if app.push.active.replace(active) == Some(active) {
		return;
	}
	for host in app.session.hosts() {
		if let Some(client) = link(&app.session, host) {
			client.presence(active);
		}
	}
	if active {
		app.push.cleared = None;
		clear_seen(app);
	}
	// The hosts' live surfaces show as the app leaves and end as it comes
	// back ([`live`]), with this phase rather than whatever renders next:
	// an app the system started without a window renders nothing.
	sync(app);
}

/// What each remote host pushes to this phone by itself right now.
///
/// The hosts are those that acknowledged this phone's grant on the
/// connection they are on, each with what the grant said to push. Nothing
/// while the system gave no push token, when no push may arrive at all.
pub fn pushing(app: &Tern) -> Vec<(HostId, Pushes)> {
	let (Some(Ok(_)), Some(seen)) = (&app.push.token, &app.push.seen) else {
		return Vec::new();
	};
	app.session
		.hosts()
		.iter()
		.filter_map(|host| {
			let acked = acknowledged(&seen.hosts, &app.push.pushing, host.address())?;
			Some((host.id, Pushes { needs: acked.needs, turns: acked.turns }))
		})
		.collect()
}

/// What the host at `address` pushes: what it acknowledged (`acked`) on the
/// connection the window has to it now (`seen`); `None` when it is not
/// attached or has not acknowledged on this connection.
fn acknowledged<'a>(seen: &[SeenHost], acked: &'a [Pushing], address: &str) -> Option<&'a Pushing> {
	let conn = seen.iter().find(|h| h.address == address)?.conn?;
	acked
		.iter()
		.find(|p| p.address == address && p.conn == conn)
}

/// The id of the notification pane `pane`'s host pushes about it, when the
/// host holds one of the grants `held` (grant id, host address).
fn pushed_id(session: &Session, held: &[(String, String)], pane: u64) -> Option<String> {
	let host = session.remote_host_of(pane)?;
	let (grant, _) = held.iter().find(|(_, address)| address == host.address())?;
	Some(push::id(grant, native(pane)))
}

/// Removes the pushed notification about the pane in sight while the app
/// is in front, once per pane the focus comes to. Only that pane's: what
/// the window knows of the others may predate what their host pushed while
/// the app was suspended.
fn clear_seen(app: &mut Tern) {
	if app.push.active != Some(true) {
		return;
	}
	let (Some(pane), Some(held)) = (app.session.focus_id(), &app.push.held) else {
		return;
	};
	if app.push.cleared == Some(pane) {
		return;
	}
	app.push.cleared = Some(pane);
	if let Some(id) = pushed_id(&app.session, held, pane) {
		app.system.remove_notification(&id);
	}
}

/// A click on notification `id`, on the notification or any of its
/// buttons alike.
///
/// True for a pushed one (`<grant>.pane-<digits>`), whose host's session
/// opens on its pane, once its host is attached, and for a host's live
/// surface where a tap on one is a notification's (`<grant>.activity`),
/// whose session opens on the pane that waits. An id of a grant this
/// phone does not hold opens nothing. There is no button to say: what
/// arrived by push never answers an approval.
pub fn clicked(app: &mut Tern, id: &str) -> bool {
	if push::pushed(id).is_none() && push::surface(id).is_none() {
		return false;
	}
	app.push.click = Some(Click { id: id.to_owned(), asked: false, since: Instant::now() });
	follow(app);
	true
}

/// Opens host `host`'s session on its pane `pane` (its daemon's number,
/// which cannot name another host's pane): all a pushed notification's
/// click does.
fn open(app: &mut Tern, host: HostId, pane: u64) {
	app.session.switch_host(host);
	super::notices::bring_forward(app, Some(tagged(host, pane)));
}

/// Opens host `host`'s session on its pane that waits on the user, if one
/// does, else where that session was: all a tap on the host's live surface
/// does. Like [`open`], it has no button to pass on.
fn open_surface(app: &mut Tern, host: HostId) {
	app.session.switch_host(host);
	super::notices::bring_forward(app, live::waiting(&app.session, host));
}

/// Whether `pushed` already covers every notification `agents` wants for
/// host `host`: when the host pushes via APNs/FCM directly, holding the phone
/// awake in the background for 30 s burns battery without adding alerts.
fn push_covers_all(agents: &AgentSettings, pushed: &[(HostId, Pushes)], host: HostId) -> bool {
	let Some((_, its)) = pushed.iter().find(|(id, _)| *id == host) else {
		return false;
	};
	(!agents.notify_needs_attention || its.needs) && (!agents.notify_turn_finished || its.turns)
}

/// Whether the app asks the system to keep it running a while after it
/// leaves the screen (`System::set_background_grace`): exactly while that
/// can matter. Something would notify (Needs attention or Turn finished is
/// on) about a connected remote host ([`super::notices::asks_ahead`]), a
/// program in one of that host's `panes` is under way, and that host is not
/// already pushing those alerts itself via APNs/FCM (`pushed`). An idle app
/// — or one whose hosts already push — lets the OS suspend it immediately.
fn grace(
	agents: &AgentSettings,
	hosts: &[Host],
	panes: &[Pane],
	pushed: &[(HostId, Pushes)],
) -> bool {
	super::notices::asks_ahead(agents, hosts)
		&& panes.iter().any(|pane| {
			let host = host_of(pane.id);
			pane.busy()
				&& !push_covers_all(agents, pushed, host)
				&& hosts
					.iter()
					.any(|h| h.id == host && !h.is_local() && h.link.state == HostState::Connected)
		})
}

/// Asks the system to keep the app running a while after it leaves the
/// screen, or lets it go: while a host's program is under way without push
/// coverage ([`grace`]), and until every answer from a live surface's button
/// was posted, which the system may have launched the app for.
fn hold(app: &mut Tern) {
	let pushed = pushing(app);
	let session = &app.session;
	let on = app.push.posting > 0
		|| grace(&session.settings.agents, session.hosts(), &session.panes, &pushed);
	app.system.set_background_grace(on);
}

/// Whether the hosts are asked for live activities: Live Activity is on
/// and the system has them.
const fn live_asked(app: &Tern) -> bool {
	app.session.settings.agents.live_activity && app.system.live_activities()
}

/// Whether Settings shows the Live Activity switch: on a phone whose
/// system has live activities.
pub const fn live_offered(app: &Tern) -> bool {
	super::phone::client(app) && app.system.live_activities()
}

/// Keeps push in step with what the app wants now.
///
/// Registers once push is wanted, asks for the system's grace while a
/// host's program is under way, tells the worker what is wanted when that
/// changed, shows, updates and ends the hosts' live surfaces, and has a
/// waiting click followed when its host arrived.
pub fn sync(app: &mut Tern) {
	if !super::phone::client(app) {
		return;
	}
	hold(app);
	if !app.push.asked
		&& super::notices::asks_ahead(&app.session.settings.agents, app.session.hosts())
		&& app
			.session
			.hosts()
			.iter()
			.any(|host| pushes(&app.session, host) && host.link.state == HostState::Connected)
	{
		app.push.asked = true;
		app.system.register_push();
	}
	watch(app);
	// Before the worker hears: an ended surface's token goes with this
	// pass.
	live::sync(app);
	if app.session.is_ephemeral() {
		app.push.held.get_or_insert_default();
	} else if changed(app) {
		want(app);
	}
	clear_seen(app);
	// Followed from `poll`: a click switches sessions, which this render
	// already drew.
	if due(app) {
		app.service_wake(Capability::Push).wake();
	}
}

/// Brings push in step with what the worker reports.
///
/// Takes the grants the worker holds now and the hand-overs the hosts
/// acknowledged, brings the live surfaces in step with them, lets go of
/// the system's grace once the answers it was held for were posted, and
/// follows a waiting click.
pub fn poll(app: &mut Tern) {
	let news = app.push.worker.as_ref().map_or_default(Worker::poll);
	if news.answered > 0 {
		app.push.posting = app.push.posting.saturating_sub(news.answered);
		hold(app);
	}
	let told = news.keys.is_some() || news.pushing.is_some();
	if let Some(pushing) = news.pushing {
		app.push.pushing = pushing;
	}
	if let Some(held) = news.keys {
		let mut keys: Vec<PushKey> = Vec::with_capacity(held.len());
		let mut grants = Vec::with_capacity(held.len());
		for held in held {
			grants.push((held.key.grant.clone(), held.address));
			keys.push(held.key);
		}
		app.system.set_push_keys(&keys);
		// A grant that ended posts no more: its surface ends with it, and
		// no activity is left to have a token.
		for ended in &app.push.keys {
			if !keys.iter().any(|key| key.grant == ended.grant) {
				app.system
					.end_live_activity(&ended.grant, None, LiveActivityEnd::Now);
			}
		}
		app.push
			.tokens
			.retain(|(of, _)| keys.iter().any(|key| key.grant == *of));
		app.push.held = Some(grants);
		app.push.keys = keys;
	}
	// A grant just read or acknowledged may have a surface to show or end.
	if told {
		sync(app);
	}
	follow(app);
}

/// Host `host`'s connection while it is attached and remote.
fn link<'a>(session: &'a Session, host: &Host) -> Option<&'a crate::daemon::client::Client> {
	let attached =
		!host.is_local() && matches!(host.link.state, HostState::Connected | HostState::Stalled);
	attached.then(|| session.screen_client(host.id)).flatten()
}

/// Whether `host` may push: a remote host, but not the demo computer, which
/// runs inside this app and tells it everything itself.
fn pushes(session: &Session, host: &Host) -> bool {
	!host.is_local()
		&& !session
			.host_spec(host.id)
			.is_some_and(|spec| spec.is_demo())
}

/// Tells the system whose pushes the app in front shows by itself: those of
/// the hosts that answer it now. One it lost, or never reached, says nothing
/// here, so its push shows as ever. Older hosts push for every window but
/// show the phone only one of them: keep their alerts too.
fn watch(app: &mut Tern) {
	let mut grants = Vec::new();
	if app.push.active == Some(true) {
		for (grant, address) in app.push.held.iter().flatten() {
			let answers = app.session.hosts().iter().any(|h| {
				h.address() == address
					&& h.link.state == HostState::Connected
					&& h
						.link
						.client()
						.is_none_or(crate::daemon::client::Client::shows_every)
			});
			if answers {
				grants.push(grant.clone());
			}
		}
	}
	app.system.set_watched_grants(grants);
}

/// Whether what the last [`Want`] was made from changed.
fn changed(app: &Tern) -> bool {
	let Some(seen) = &app.push.seen else {
		return true;
	};
	let settings = &app.session.settings;
	let session = &app.session;
	app.push.fresh
		|| seen.gateway != settings.push_gateway
		|| seen.needs != settings.agents.notify_needs_attention
		|| seen.turns != settings.agents.notify_turn_finished
		|| seen.activity != live_asked(app)
		|| !session
			.hosts()
			.iter()
			.filter(|h| pushes(session, h))
			.map(|h| (h.address(), h.name.as_str(), link(session, h).is_some()))
			.eq(
				seen
					.hosts
					.iter()
					.map(|h| (h.address.as_str(), h.label.as_str(), h.conn.is_some())),
			)
}

/// Tells the worker what is wanted now. A host attached since the last
/// time is on a new connection: it gets a new number (so its grant is
/// handed over again) and hears the app's presence, which a new connection
/// takes as in front.
fn want(app: &mut Tern) {
	let before = app.push.seen.take();
	let mut hosts = Vec::new();
	let mut wants = Vec::new();
	for host in app
		.session
		.hosts()
		.iter()
		.filter(|h| pushes(&app.session, h))
	{
		let client = link(&app.session, host);
		let conn = client.map(|client| {
			let kept = before
				.as_ref()
				.and_then(|seen| seen.hosts.iter().find(|h| h.address == host.address()))
				.and_then(|h| h.conn);
			kept.unwrap_or_else(|| {
				if let Some(active) = app.push.active {
					client.presence(active);
				}
				app.push.conns += 1;
				app.push.conns
			})
		});
		let nudge = app
			.push
			.held
			.iter()
			.flatten()
			.find(|(_, address)| address == host.address())
			.map_or(0, |(grant, _)| app.push.live.nudged(grant));
		wants.push(HostWant {
			address: host.address().to_owned(),
			label: host.name.clone(),
			link: conn.zip(client.cloned()),
			nudge,
		});
		hosts.push(SeenHost { address: host.address().to_owned(), label: host.name.clone(), conn });
	}
	// A saved host out of the window (disconnected, not forgotten) keeps
	// its grant.
	for saved in remote::hosts()
		.into_iter()
		.filter(|saved| !saved.spec.is_demo())
	{
		let address = saved.spec.to_string();
		if !wants.iter().any(|w| w.address == address) {
			let label = saved.name.unwrap_or_else(|| saved.spec.name());
			wants.push(HostWant { address, label, link: None, nudge: 0 });
		}
	}
	let settings = &app.session.settings;
	let wanted = Want {
		gateway:     gateway::origin(settings.push_gateway.as_deref()).map_err(|e| e.to_string()),
		bundle:      stencil_platform::app_identity().id.clone(),
		token:       app.push.token.clone().and_then(Result::ok),
		needs:       settings.agents.notify_needs_attention,
		turns:       settings.agents.notify_turn_finished,
		device:      crate::daemon::identity::hostname(),
		hosts:       wants,
		activity:    live_asked(app),
		start_token: app.push.start.clone(),
		tokens:      app.push.tokens.clone(),
	};
	app.push.seen = Some(Seen {
		gateway: settings.push_gateway.clone(),
		needs: wanted.needs,
		turns: wanted.turns,
		activity: wanted.activity,
		hosts,
	});
	app.push.fresh = false;
	if let Some(worker) = worker(app) {
		worker.want(wanted);
	}
}

/// The push worker, started at its first use; `None` when it cannot
/// start (not tried again).
fn worker(app: &mut Tern) -> Option<&Worker> {
	if app.push.worker.is_none() && !app.push.stopped {
		match Worker::start(stencil_secrets::secrets(), app.service_wake(Capability::Push)) {
			Ok(worker) => app.push.worker = Some(worker),
			Err(error) => {
				tracing::error!(%error, "cannot start the push worker");
				app.push.stopped = true;
				// Nobody will read the grants: a click has none to wait for.
				app.push.held.get_or_insert_default();
			},
		}
	}
	app.push.worker.as_ref()
}

/// Where the host a click is about stands.
enum Reach {
	/// Attached: its session can open.
	Attached(HostId),
	/// Connecting; it attaches or fails by itself.
	Coming,
	/// In the window without a live connection, or saved and out of it.
	Down,
	/// Not a host this phone knows any more.
	Gone,
}

/// Where the host at `address` stands.
fn reach(session: &Session, address: &str, saved: impl FnOnce() -> bool) -> Reach {
	let Some(host) = session.hosts().iter().find(|h| h.address() == address) else {
		return if saved() { Reach::Down } else { Reach::Gone };
	};
	if link(session, host).is_some() {
		return Reach::Attached(host.id);
	}
	match host.link.state {
		HostState::Connecting | HostState::Resuming | HostState::Verify(_) => Reach::Coming,
		_ => Reach::Down,
	}
}

/// What the waiting click is about, as far as it is known.
enum Target {
	/// No click waits, or the grants are not known yet: nothing to follow
	/// for now.
	Pending,
	/// The click names a grant this phone does not hold: it leads nowhere.
	Unheld,
	/// The host's address and the pane's id as its daemon numbers it;
	/// `None` for a click on the host's live surface, which names no pane.
	Pane(String, Option<u64>),
}

/// What the waiting click is about: its host and pane once the grants are
/// known.
fn target(app: &Tern) -> Target {
	let (Some(click), Some(held)) = (app.push.click.as_ref(), app.push.held.as_ref()) else {
		return Target::Pending;
	};
	if let Some(grant) = push::surface(&click.id) {
		return held
			.iter()
			.find(|(of, _)| of == grant)
			.map_or(Target::Unheld, |(_, address)| Target::Pane(address.clone(), None));
	}
	push::pane_of(&click.id, held)
		.map_or(Target::Unheld, |(address, pane)| Target::Pane(address.to_owned(), Some(pane)))
}

/// Whether [`follow`] has something to do for the waiting click: its grant
/// is known and its host attached, or cannot be waited for.
fn due(app: &Tern) -> bool {
	match target(app) {
		Target::Pending => false,
		Target::Unheld => true,
		Target::Pane(address, _) => match reach(&app.session, &address, || true) {
			Reach::Coming => false,
			// Asked to connect and trying: it attaches or fails by itself.
			Reach::Down => {
				!(app.push.click.as_ref().is_some_and(|click| click.asked)
					&& reconnecting(&app.session, &address))
			},
			Reach::Attached(_) | Reach::Gone => true,
		},
	}
}

/// Whether the host at `address` is in the window with its link trying
/// again by itself.
fn reconnecting(session: &Session, address: &str) -> bool {
	session
		.hosts()
		.iter()
		.any(|h| h.address() == address && matches!(h.link.state, HostState::Reconnecting { .. }))
}

/// Follows the waiting click as far as it goes now: opens its host's
/// session on the pane when the host is attached, asks the host to connect
/// (once) when it is not, and drops a click whose grant is unknown or whose
/// host stays unreachable.
fn follow(app: &mut Tern) {
	let (address, pane) = match target(app) {
		Target::Pending => return,
		Target::Unheld => {
			app.push.click = None;
			return;
		},
		Target::Pane(address, pane) => (address, pane),
	};
	let saved = || {
		!app.session.is_ephemeral()
			&& remote::hosts()
				.iter()
				.any(|h| h.spec.to_string() == address)
	};
	match reach(&app.session, &address, saved) {
		Reach::Attached(host) => {
			let Some(click) = app.push.click.take() else {
				return;
			};
			if click.since.elapsed() <= CLICK_WAIT {
				match pane {
					Some(pane) => open(app, host, pane),
					None => open_surface(app, host),
				}
			}
		},
		Reach::Coming => {},
		Reach::Down => {
			let asked = app
				.push
				.click
				.as_mut()
				.is_some_and(|click| std::mem::replace(&mut click.asked, true));
			if asked {
				if !reconnecting(&app.session, &address) {
					app.push.click = None;
				}
			} else if let Err(error) = app.session.add_host(&address) {
				tracing::warn!(%error, "cannot connect to a pushed notification's host");
				app.push.click = None;
			} else {
				app.render();
			}
		},
		Reach::Gone => app.push.click = None,
	}
}

#[cfg(test)]
mod tests {
	use stencil_window::system::PushService;

	use super::*;
	use crate::session::tests::Played;

	/// A window on a session whose shells never start.
	fn desktop() -> Tern {
		let settings = crate::settings::Settings::default();
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app
	}

	/// The same as the phone client.
	fn phone() -> Tern {
		let mut app = desktop();
		app.ui.set_viewport(390.0, 844.0, 3.0);
		super::super::phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone shell");
		app
	}

	/// What a pane's program was sent.
	type Sent = std::sync::Arc<parking_lot::Mutex<Vec<u8>>>;

	/// A remote program's link that keeps what it is sent.
	struct Keeps(Sent);

	impl stencil_term::Link for Keeps {
		fn write(&mut self, bytes: &[u8]) {
			self.0.lock().extend_from_slice(bytes);
		}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
			self.0.lock().extend_from_slice(text.as_bytes());
		}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}
	}

	/// Makes pane `pane`'s program one that waits on an approval (a surface
	/// node with `status:"ask"`): what it is sent from now on.
	fn asking(session: &mut Session, pane: u64) -> Sent {
		let sent = Sent::default();
		let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		let hello = serde_json::json!({ "q": "hello", "v": [1], "app": "omp", "features": [] });
		let open = serde_json::json!({ "id": "s1", "mode": "inline" });
		let frame = serde_json::json!({
			"sf": "s1",
			"s": 1,
			"ops": [["add", "ask", "s1", null, {
				"id": "ask",
				"k": "text",
				"p": { "text": "Allow edit?", "status": "ask" },
			}]],
		});
		for (verb, body) in [("q", hello), ("o", open), ("f", frame)] {
			screen.feed(format!("\x1b_tsp;{verb};{body}\x1b\\").as_bytes());
		}
		let inbox = stencil_term::Inbox::new();
		let mut term = stencil_term::Terminal::remote(screen, Keeps(Sent::clone(&sent)), &inbox);
		term.respond(|_| {});
		session.pane_mut(pane).expect("the pane").term = Some(term);
		sent.lock().clear();
		sent
	}

	/// Whether pane `pane`'s program waits on an approval.
	fn asks(app: &Tern, pane: u64) -> bool {
		app.session
			.pane(pane)
			.and_then(|p| p.term.as_ref())
			.is_some_and(|term| {
				crate::attention::prompt(term.screen(), "").is_some_and(|p| p.is_tool_approval())
			})
	}

	#[test]
	fn a_button_on_a_pushed_notification_only_opens_its_pane() {
		use stencil_window::system::{HasSystem as _, SystemEvent};

		let mut app = phone();
		let home = app.session.space;
		let host = app.session.stage_host("me@devbox").expect("a host");
		app.session.new_space_on(host, None);
		let pane = app
			.session
			.panes
			.iter()
			.find(|p| host_of(p.id) == host)
			.map(|p| p.id)
			.expect("a pane on the host");
		let sent = asking(&mut app.session, pane);
		assert!(asks(&app, pane), "the pane waits on an approval");
		app.session.switch_space(home);
		assert_ne!(app.session.focus_id(), Some(pane));
		let address = app.session.host(host).expect("staged").address().to_owned();
		app.push.held = Some(vec![(String::from("g2"), address)]);

		// The gateway sent an alert with the approval's buttons for this
		// pane, and "Allow once" was pressed on it.
		app.system_event(&SystemEvent::NotificationClicked {
			id:     push::id("g2", native(pane)),
			action: Some(String::from("allow-once")),
		});
		assert!(app.push.click.is_some(), "a pushed click, waiting for its host to attach");
		assert!(sent.lock().is_empty(), "nothing went to the program");
		// Its host attached: what the click does then.
		open(&mut app, host, native(pane));
		assert_eq!(app.session.focus_id(), Some(pane), "Tern is on the pane");
		assert!(super::super::notices::take_raise(&mut app), "and comes forward");
		assert!(sent.lock().is_empty(), "nothing went to the program");
		assert!(asks(&app, pane), "the approval is still the user's to answer");
	}

	#[test]
	fn a_button_answers_an_approval_only_on_a_notification_this_window_posted() {
		use stencil_window::system::AppPhase;

		use super::super::notices;
		use crate::session::Alert;

		// A phone in the background; a pane waits on an approval, and the
		// window posted nothing about it. A push under the local id carries
		// the approval's buttons, and "Allow once" is pressed.
		let mut app = phone();
		let home = app.session.space;
		let host = app.session.stage_host("me@devbox").expect("a host");
		app.session.new_space_on(host, None);
		let pane = app
			.session
			.panes
			.iter()
			.find(|p| host_of(p.id) == host)
			.map(|p| p.id)
			.expect("a pane on the host");
		let sent = asking(&mut app.session, pane);
		assert!(asks(&app, pane), "the pane waits on an approval");
		app.session.switch_space(home);
		notices::phase(&mut app, AppPhase::Background);
		let own = format!("pane:{pane}");
		assert!(notices::clicked(&mut app, &own, Some("allow-once")));
		assert!(notices::take_raise(&mut app), "it acts as a tap: Tern comes forward");
		assert_eq!(app.session.focus_id(), Some(pane), "on the pane");
		assert!(sent.lock().is_empty(), "nothing went to the program");
		assert!(asks(&app, pane), "the approval is still the user's to answer");

		// The window posts its own notification about the pane: its button
		// answers.
		app.session.switch_space(home);
		app.session
			.record(pane, Alert::Waiting, String::from("Allow edit?"));
		notices::sync(&mut app);
		assert!(notices::clicked(&mut app, &own, Some("allow-once")));
		assert!(!notices::take_raise(&mut app), "answered: Tern stays where it is");

		// The user saw the pane since: that notification is gone, and a
		// button under its id answers nothing again.
		app.session.focus(pane);
		notices::phase(&mut app, AppPhase::Active);
		notices::phase(&mut app, AppPhase::Background);
		assert!(notices::clicked(&mut app, &own, Some("allow-once")));
		assert!(notices::take_raise(&mut app), "a tap again");

		// A desktop shows no pushes: its notifications' buttons answer as
		// they did.
		let mut window = desktop();
		let local = window.session.focus_id().expect("a pane");
		asking(&mut window.session, local);
		assert!(notices::clicked(&mut window, &format!("pane:{local}"), Some("allow-once")));
		assert!(!notices::take_raise(&mut window), "answered without coming forward");
	}

	#[test]
	fn the_status_follows_the_settings_then_the_systems_answer() {
		let mut app = phone();
		assert_eq!(status(&app), Status::Waiting);
		token(&mut app, &Err(String::from("no APNs entitlement")));
		assert_eq!(status(&app), Status::Unavailable(String::from("no APNs entitlement")));
		let given = PushToken { service: PushService::Fcm, token: String::from("t") };
		token(&mut app, &Ok(given));
		assert_eq!(status(&app), Status::On);
		app.session.settings.push_gateway = Some(String::from("http://push.example.org"));
		assert!(matches!(status(&app), Status::Unavailable(_)), "a gateway that cannot be used");
		app.session.settings.agents.notify_needs_attention = false;
		assert_eq!(status(&app), Status::Off, "both settings off");
		app.session.settings.agents.notify_turn_finished = true;
		app.session.settings.push_gateway = None;
		assert_eq!(status(&app), Status::On, "either setting keeps it on");
	}

	#[test]
	fn a_phone_registers_once_a_remote_host_is_connected() {
		let mut app = phone();
		sync(&mut app);
		assert!(!app.push.asked, "this machine alone");
		let host = app.session.stage_host("me@devbox").expect("a host");
		sync(&mut app);
		assert!(!app.push.asked, "still connecting");
		app.session.set_host_state(host, HostState::Connected);
		sync(&mut app);
		assert!(app.push.asked);
		assert!(app.push.worker.is_none(), "a headless session talks to no gateway");

		let mut window = desktop();
		let host = window.session.stage_host("me@devbox").expect("a host");
		window.session.set_host_state(host, HostState::Connected);
		sync(&mut window);
		assert!(!window.push.asked, "a desktop has no push service");
	}

	#[test]
	fn a_host_pushes_what_it_acknowledged_on_the_connection_it_is_on() {
		let seen = |conn| {
			vec![SeenHost { address: String::from("me@devbox"), label: String::from("devbox"), conn }]
		};
		let acked = [Pushing {
			address:  String::from("me@devbox"),
			conn:     2,
			needs:    true,
			turns:    false,
			activity: true,
		}];
		assert_eq!(acknowledged(&seen(Some(2)), &acked, "me@devbox"), Some(&acked[0]));
		assert_eq!(acknowledged(&seen(Some(3)), &acked, "me@devbox"), None, "a new connection");
		assert_eq!(acknowledged(&seen(None), &acked, "me@devbox"), None, "not attached");
		assert_eq!(acknowledged(&seen(Some(2)), &[], "me@devbox"), None, "nothing acknowledged");
		assert_eq!(acknowledged(&seen(Some(2)), &acked, "me@mini"), None, "another host");
	}

	#[test]
	fn a_phone_showing_only_one_window_keeps_the_hosts_alerts() {
		use crate::daemon::{client, identity::Identity, wire};

		let mut app = phone();
		let version = wire::EVERY_LEVEL - 1;
		let welcome = client::Welcome {
			ids: 1 << 20,
			layout: None,
			identity: Identity::local(),
			conn: 1,
			build: None,
			version,
			plugins: None,
			window: Some(String::from("2")),
		};
		let host = app
			.session
			.attach_client("me@devbox", client::Client::replaying(version), welcome)
			.expect("a host");
		let address = app
			.session
			.host(host)
			.expect("attached")
			.address()
			.to_owned();
		app.push.held = Some(vec![(String::from("g1"), address)]);
		presence(&mut app, true);
		assert_eq!(app.system.json()["watchedGrants"], serde_json::json!([]));
	}

	#[test]
	fn the_pane_in_sight_names_its_pushed_notification() {
		let settings = crate::settings::Settings::default();
		let mut s = Session::new(settings, std::env::temp_dir(), true);
		let local = s.focus_id().expect("a pane");
		let host = s.stage_host("me@devbox").expect("a host");
		s.new_space_on(host, None);
		let remote = s
			.panes
			.iter()
			.find(|pane| host_of(pane.id) == host)
			.map(|pane| pane.id)
			.expect("a pane on the host");
		let address = s.host(host).expect("staged").address().to_owned();
		let held = [(String::from("g2"), address)];
		assert_eq!(pushed_id(&s, &held, remote), Some(format!("g2.pane-{}", native(remote))));
		assert_eq!(pushed_id(&s, &held, local), None, "this machine pushes nothing");
		assert_eq!(pushed_id(&s, &[], remote), None, "a host without a grant");
	}

	#[test]
	fn grace_is_asked_only_while_a_connected_hosts_program_is_under_way() {
		use crate::session::Running;

		/// Whether session `s` asks for the grace without push coverage.
		fn asks(s: &Session) -> bool {
			grace(&s.settings.agents, s.hosts(), &s.panes, &[])
		}

		/// Starts (`on`) or ends a command in pane `pane`.
		fn run(s: &mut Session, pane: u64, on: bool) {
			let running =
				on.then(|| Running { line: String::from("omp"), started: Instant::now() });
			s.pane_mut(pane).expect("the pane").commands.running = running;
		}

		let settings = crate::settings::Settings::default();
		let mut s = Session::new(settings, std::env::temp_dir(), true);
		let local = s.focus_id().expect("a pane");
		run(&mut s, local, true);
		assert!(!asks(&s), "no remote host: this machine's programs need no grace");

		let host = s.stage_host("me@devbox").expect("a host");
		s.set_host_state(host, HostState::Connected);
		s.new_space_on(host, None);
		let remote = s
			.panes
			.iter()
			.find(|pane| host_of(pane.id) == host)
			.map(|pane| pane.id)
			.expect("a pane on the host");
		s.settings.agents.notify_needs_attention = false;
		run(&mut s, remote, true);
		assert!(!asks(&s), "a host, but both settings off: nothing would notify");
		s.settings.agents.notify_needs_attention = true;
		run(&mut s, remote, false);
		assert!(!asks(&s), "a host and a setting on, but nothing is under way there");

		run(&mut s, remote, true);
		assert!(asks(&s), "an agent under way may start waiting once the app left the screen");
		s.settings.agents.notify_needs_attention = false;
		s.settings.agents.notify_turn_finished = true;
		assert!(asks(&s), "either setting notifies");
		s.set_host_state(host, HostState::Failed(String::from("unreachable")));
		assert!(!asks(&s), "a host that is not connected says nothing");
		s.set_host_state(host, HostState::Connected);
		assert!(asks(&s));

		// When the host already pushes the configured alerts via APNs/FCM,
		// skip the 30 s background grace so the phone suspends immediately.
		let full_push = [(host, Pushes { needs: true, turns: true })];
		assert!(
			!grace(&s.settings.agents, s.hosts(), &s.panes, &full_push),
			"push-covered host needs no background grace"
		);
		let needs_only = [(host, Pushes { needs: true, turns: false })];
		assert!(
			grace(&s.settings.agents, s.hosts(), &s.panes, &needs_only),
			"turn_finished is enabled without push coverage, so grace still applies"
		);

		run(&mut s, remote, false);
		assert!(!asks(&s), "the agent finished: an idle app is not kept running");
	}

	#[test]
	fn a_pushed_click_opens_its_hosts_pane_and_other_ids_are_left_alone() {
		let mut app = phone();
		let local = app.session.focus_id().expect("a pane");
		assert!(!clicked(&mut app, &format!("pane:{local}")), "a local id is not pushed");
		assert!(!clicked(&mut app, "g2.pane-x"), "malformed");
		assert!(app.push.click.is_none());

		// A headless session holds no grants and knows it from its first
		// render: a pushed click opens nothing.
		assert_eq!(app.push.held, Some(Vec::new()));
		assert!(clicked(&mut app, "g2.pane-7"));
		assert!(app.push.click.is_none());

		// A phone at a cold start, before its worker read the grants from
		// the secret store: the click waits for them.
		app.push.held = None;
		assert!(clicked(&mut app, "g2.pane-7"));
		assert!(app.push.click.is_some());
		poll(&mut app);
		assert!(app.push.click.is_some(), "still not read");
		assert!(!due(&app));
		let host = app.session.stage_host("me@devbox").expect("a host");
		let address = app.session.host(host).expect("staged").address().to_owned();
		app.push.held = Some(vec![(String::from("g2"), address)]);
		poll(&mut app);
		assert!(app.push.click.is_some(), "its host is still connecting");
		assert!(!due(&app));
		app.session
			.set_host_state(host, HostState::Failed(String::from("unreachable")));
		assert!(due(&app), "nothing to wait for");

		// A grant this phone does not hold opens nothing.
		assert!(clicked(&mut app, "other.pane-7"));
		assert!(app.push.click.is_none());
		assert!(!super::super::notices::take_raise(&mut app));

		// A tap on a host's live surface waits for its host as a pane's
		// notification does, and one of a grant not held leads nowhere.
		app.session.set_host_state(host, HostState::Connecting);
		assert!(clicked(&mut app, "g2.activity"));
		assert!(app.push.click.is_some(), "its host is still connecting");
		assert!(!due(&app));
		assert!(clicked(&mut app, "other.activity"));
		assert!(app.push.click.is_none());
		assert!(!clicked(&mut app, ".activity"), "no grant named");
	}

	/// The system's tokens as the next [`Want`] would say them.
	fn tokens(app: &Tern) -> Vec<(&str, Option<&str>)> {
		app.push
			.tokens
			.iter()
			.map(|(grant, token)| (grant.as_str(), token.as_deref()))
			.collect()
	}

	#[test]
	fn a_live_activitys_tokens_are_kept_for_the_worker_as_the_system_says_them() {
		let mut app = phone();
		assert_eq!(app.push.start, None, "the system has not said");
		live_token(&mut app, None, Some("80af"));
		assert_eq!(app.push.start, Some(Some(String::from("80af"))));
		assert!(std::mem::take(&mut app.push.fresh), "the worker is to hear");
		live_token(&mut app, None, Some("80af"));
		assert!(!app.push.fresh, "said twice, told once");
		live_token(&mut app, None, None);
		assert_eq!(app.push.start, Some(None), "gone is not unknown: the gateway is told");
		assert!(std::mem::take(&mut app.push.fresh));

		live_token(&mut app, Some("g2"), Some("80b0"));
		live_token(&mut app, Some("g3"), Some("80b1"));
		live_token(&mut app, Some("g2"), Some("80b2"));
		assert_eq!(tokens(&app), [("g2", Some("80b2")), ("g3", Some("80b1"))]);
		assert!(std::mem::take(&mut app.push.fresh));
		live_token(&mut app, Some("g3"), None);
		assert_eq!(tokens(&app), [("g2", Some("80b2")), ("g3", None)]);
		assert!(app.push.fresh);
	}

	#[test]
	fn back_in_front_or_switched_off_a_hosts_surface_ends_and_its_token_goes() {
		let mut app = phone();
		let key =
			PushKey { grant: String::from("g2"), key: [7; 32], host: String::from("devbox") };
		app.push.keys = vec![key];
		app.push.held = Some(vec![(String::from("g2"), String::from("me@devbox"))]);
		live_token(&mut app, Some("g2"), Some("80b0"));
		app.push.fresh = false;

		// Away: the surface the host's push started stays.
		app.push.active = Some(false);
		live::sync(&mut app);
		assert_eq!(tokens(&app), [("g2", Some("80b0"))]);
		assert!(!app.push.fresh);

		app.push.active = Some(true);
		live::sync(&mut app);
		assert_eq!(tokens(&app), [("g2", None)], "ended: nothing can update it any more");
		assert!(std::mem::take(&mut app.push.fresh), "the gateway is to forget the token");

		// Away again with a new activity, then Live Activity goes off.
		app.push.active = Some(false);
		live_token(&mut app, Some("g2"), Some("80b3"));
		app.push.fresh = false;
		live::sync(&mut app);
		assert_eq!(tokens(&app), [("g2", Some("80b3"))]);
		app.session.settings.agents.live_activity = false;
		live::sync(&mut app);
		assert_eq!(tokens(&app), [("g2", None)]);
		assert!(app.push.fresh);
		assert!(!live_asked(&app), "and no host is asked for one");
	}

	/// Has pane `pane`'s program report `status` (the fields of an OSC 7501
	/// report).
	fn report(s: &mut Session, pane: u64, status: &str) {
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(format!("\x1b]7501;{status}\x07").as_bytes());
		let feed = stencil_term::Inbox::new();
		let term = stencil_term::Terminal::remote(screen, Played, &feed);
		s.pane_mut(pane).expect("the pane").term = Some(term);
	}

	/// The one live surface the system shows: its content state, and what
	/// its sealed part says under grant `g2`'s key.
	fn surface(app: &Tern) -> (serde_json::Value, serde_json::Value) {
		let shown = app.system.shown_live_activities();
		assert_eq!(shown.len(), 1, "one surface per host");
		assert_eq!((shown[0].id.as_str(), shown[0].alert), ("g2", false));
		let state: serde_json::Value = serde_json::from_str(&shown[0].state).expect("JSON");
		let sealed = state["sealed"].as_str().expect("a sealed part");
		let plain = crate::sealed::open(&[7; 32], "g2", "g2.activity", "activity", sealed)
			.expect("it opens under the grant's key");
		let said = serde_json::from_slice(&plain).expect("JSON");
		(state, said)
	}

	#[test]
	fn away_a_posting_hosts_agents_show_on_its_surface_until_the_app_is_back() {
		let mut app = phone();
		let host = app.session.stage_host("me@devbox").expect("a host");
		app.session.set_host_state(host, HostState::Connected);
		app.session.new_space_on(host, None);
		let pane = app
			.session
			.panes
			.iter()
			.find(|pane| host_of(pane.id) == host)
			.map(|pane| pane.id)
			.expect("a pane on the host");
		let address = app.session.host(host).expect("staged").address().to_owned();
		// The host holds grant `g2` and acknowledged it with live
		// activities on the connection it is on.
		let key =
			PushKey { grant: String::from("g2"), key: [7; 32], host: String::from("devbox") };
		app.push.keys = vec![key];
		app.push.held = Some(vec![(String::from("g2"), address.clone())]);
		let seen =
			SeenHost { address: address.clone(), label: String::from("devbox"), conn: Some(1) };
		app.push.seen = Some(Seen {
			gateway:  None,
			needs:    true,
			turns:    false,
			activity: true,
			hosts:    vec![seen],
		});
		app.push.pushing =
			vec![Pushing { address, conn: 1, needs: true, turns: false, activity: true }];

		report(&mut app.session, pane, "state=working:app=omp");
		app.push.active = Some(true);
		live::sync(&mut app);
		assert!(app.system.shown_live_activities().is_empty(), "in front, Tern itself shows it");

		app.push.active = Some(false);
		live::sync(&mut app);
		let (clear, first) = surface(&app);
		assert_eq!(
			(first["state"].as_str(), first["working"].as_u64(), first["waiting"].as_u64()),
			(Some("working"), Some(1), Some(0))
		);
		for member in ["state", "working", "waiting", "since", "at", "seq"] {
			assert_eq!(clear[member], first[member], "{member}: the clear members repeat the text");
		}
		assert_eq!(first["host"].as_str(), Some("devbox"));
		assert_eq!(app.push.live.nudged("g2"), 0, "nothing to ask the host for");
		live::sync(&mut app);
		assert_eq!(surface(&app).1["seq"], first["seq"], "nothing changed, nothing shown again");

		// The agent asks: the surface says so, without buttons (only the
		// host names the approval), and the host is nudged to post them.
		let asks = "state=blocked:kind=permission:app=omp:msg=QWxsb3cgZWRpdD8=";
		report(&mut app.session, pane, asks);
		live::sync(&mut app);
		let (_, second) = surface(&app);
		assert_eq!(
			(second["state"].as_str(), second["working"].as_u64(), second["waiting"].as_u64()),
			(Some("waiting"), Some(0), Some(1))
		);
		assert_eq!(second["message"].as_str(), Some("Allow edit?"));
		assert!(second["ask"].get("id").is_none(), "only the host mints answerable ids");
		assert_eq!(second["ask"]["text"].as_str(), Some("Allow edit?"));
		assert_eq!(second["ask"]["short"].as_str(), Some("Edit file?"));
		assert!(second["seq"].as_u64() > first["seq"].as_u64(), "a view never goes back");
		assert!(second["since"].as_u64() >= first["since"].as_u64());
		assert_eq!(app.push.live.nudged("g2"), 1);

		// The host stops acknowledging (a new connection): what the window
		// knows is no longer shown over what the host pushes.
		app.push.pushing.clear();
		report(&mut app.session, pane, "state=working:app=omp");
		live::sync(&mut app);
		assert_eq!(surface(&app).1["seq"], second["seq"]);

		app.push.active = Some(true);
		live::sync(&mut app);
		assert!(app.system.shown_live_activities().is_empty(), "back in front it ends");
	}

	#[test]
	fn a_tap_on_a_hosts_live_surface_opens_its_waiting_pane_and_answers_nothing() {
		use stencil_window::system::{HasSystem as _, SystemEvent};

		let mut app = phone();
		let home = app.session.space;
		let host = app.session.stage_host("me@devbox").expect("a host");
		app.session.new_space_on(host, None);
		let pane = app
			.session
			.panes
			.iter()
			.find(|p| host_of(p.id) == host)
			.map(|p| p.id)
			.expect("a pane on the host");
		let sent = asking(&mut app.session, pane);
		app.session.switch_space(home);
		let address = app.session.host(host).expect("staged").address().to_owned();
		app.push.held = Some(vec![(String::from("g2"), address)]);

		// A click under the surface's id that names a button, as a push
		// under that id could: it is a tap, whatever it names.
		app.system_event(&SystemEvent::NotificationClicked {
			id:     String::from("g2.activity"),
			action: Some(String::from("allow-once")),
		});
		assert!(app.push.click.is_some(), "a tap, waiting for its host to attach");
		assert!(sent.lock().is_empty(), "nothing went to the program");
		// Its host attached: what the tap does then.
		open_surface(&mut app, host);
		assert!(super::super::notices::take_raise(&mut app), "Tern comes forward on the host");
		assert!(sent.lock().is_empty(), "nothing went to the program");
		assert!(asks(&app, pane), "the approval is still the user's to answer");

		// With a pane of the host waiting on the user, that pane it is.
		report(&mut app.session, pane, "state=blocked:kind=permission:app=omp");
		app.session.switch_space(home);
		assert_ne!(app.session.focus_id(), Some(pane));
		open_surface(&mut app, host);
		assert_eq!(app.session.focus_id(), Some(pane));
		assert!(super::super::notices::take_raise(&mut app));
	}

	#[test]
	fn the_live_activity_switch_shows_on_a_phone_whose_system_has_them() {
		// A headless system has them, so a scenario can show and end one.
		assert!(live_offered(&phone()));
		assert!(!live_offered(&desktop()), "a desktop window is no phone");
	}
}
