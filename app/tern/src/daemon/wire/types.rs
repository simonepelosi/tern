//! Values shared by requests and replies: panes, clients, events, key parsing,
//! spawns.

use super::*;

/// A host a machine saved and shares ([`Reply::SharedHosts`]): where it is
/// and what the machine calls it. No key or secret goes with it: a device
/// connecting to it pins its key and logs in on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedHost {
	/// Its address (`user@host:port` or `user@<endpoint id>`).
	pub address: String,
	/// The display name the machine gave it, if any.
	pub name:    Option<String>,
}

/// What became of a request to stop the daemon ([`Request::Shutdown`],
/// [`Reply::Shutdown`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
	/// It stops; its machine's windows were told to quit. What it ends.
	Stopping {
		/// How many panes' programs run.
		programs: u32,
		/// How many of them are agents mid-turn.
		working:  u32,
	},
	/// Programs run and the request was not confirmed; nothing changed.
	/// Ask the user, naming these, then ask again confirmed.
	Confirm {
		/// How many panes' programs run.
		programs: u32,
		/// How many of them are agents mid-turn.
		working:  u32,
	},
	/// It will not stop, and nothing changed.
	Refused {
		/// Why, and what to do about it, in words for the user.
		reason: String,
	},
}

/// What the tray asks a window on the daemon's machine to show
/// ([`Request::Show`], [`Reply::Show`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Show {
	/// Bring Tern to the front.
	Front,
	/// Bring Tern to the front, or hide it while it is in front.
	Toggle,
	/// Bring Tern to the front on this pane, switching window, tab and
	/// session.
	Pane(u64),
	/// Open a new window.
	NewWindow,
	/// Reopen the window of this key, whose sessions the daemon keeps while
	/// no window shows them ([`Summary::kept`]); told to a window that shows
	/// it, bring that window forward.
	Window(String),
	/// Open the settings.
	Settings,
	/// Open Connect from mobile.
	Pairing,
	/// Show the quick terminal, or hide it while it has focus
	/// ([`QUICK_LEVEL`]).
	Quick,
}

/// What a phone gives a host to push notifications to it
/// ([`Request::PushGrant`]).
///
/// It says where to post, what to post with and the key only the two of
/// them hold, so the gateway and the push services carry text they cannot
/// read.
#[derive(Clone, PartialEq, Eq)]
pub struct PushGrant {
	/// The push gateway's URL (`https://…`; `http://` only for this
	/// machine's own, a test's).
	pub gateway:  String,
	/// The grant's id at the gateway (16 bytes, base64url without padding).
	pub grant:    String,
	/// Its secret there (32 bytes, base64url without padding).
	pub secret:   String,
	/// The AES-256-GCM key the phone opens the sealed text with.
	pub key:      [u8; 32],
	/// The phone's name, for logs and listings.
	pub device:   String,
	/// Push a pane that starts waiting on its user.
	pub needs:    bool,
	/// Push finished and failed turns.
	pub turns:    bool,
	/// Post what the host's agents do to the phone's live surface (an iOS
	/// Live Activity, an Android Live Update) and take its answers
	/// ([`ACTIVITY_LEVEL`]); false from a phone that knows none.
	pub activity: bool,
}

/// Without the secret and the key, which no log may hold.
impl std::fmt::Debug for PushGrant {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PushGrant")
			.field("gateway", &self.gateway)
			.field("grant", &self.grant)
			.field("device", &self.device)
			.field("needs", &self.needs)
			.field("turns", &self.turns)
			.field("activity", &self.activity)
			.finish_non_exhaustive()
	}
}

/// A plugin block type a pane runs in place of a program.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginLaunch {
	/// The block type.
	pub kind:  String,
	/// Its arguments.
	pub args:  Vec<String>,
	/// The state its `save` last returned (JSON); `None`: a fresh block.
	pub state: Option<String>,
}

/// What connects to the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
	/// A window showing panes: gets every pane's screen and output.
	Window,
	/// A script or command line: gets answers and the events it subscribed
	/// to, no screens or output.
	Cli,
	/// A client on another machine, through the network service (the daemon
	/// says so; a hello cannot claim it).
	Remote,
	/// The tray icon's helper on the daemon's machine ([`TRAY_LEVEL`]):
	/// gets answers and what it follows, no screens or output. Only its
	/// hello says so: the daemon lists it among no clients ([`Inspect`],
	/// client [`Event`]s, [`Summary::clients`]), so that a build from
	/// before the tray never reads a kind it does not know.
	Tray,
}

impl ClientKind {
	/// Whether it is a window, on the daemon's machine or another: it
	/// shows panes, so it gets their screens and output and counts where
	/// the daemon asks who looks at a window key. A script and the tray do
	/// neither.
	pub const fn is_window(self) -> bool {
		matches!(self, Self::Window | Self::Remote)
	}
}

/// How a daemon becomes another build keeping every program running
/// ([`Request::Upgrade`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handover {
	/// It `exec`s the build in place: the programs stay its children (Unix).
	InPlace,
	/// It starts a daemon process of the build and passes it every program
	/// with its pseudoterminal, then exits ([`SUCCESSOR`]): a new process,
	/// which on macOS holds the build's code identity and runs as Tern's
	/// launch agent, but which is told no exit status of the programs it
	/// did not start.
	Successor,
}

/// What the daemon asks the viewer hosting a live audio call's media
/// ([`Reply::LiveCall`]): a pane program's `live-*` query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveAsk {
	/// Start the call's peer, microphone and speaker; answer with its SDP
	/// offer.
	Offer,
	/// Apply the remote SDP answer.
	Answer {
		/// The SDP answer.
		sdp: String,
	},
	/// Stop or resume sending the microphone.
	Mute {
		/// Muted.
		muted: bool,
	},
	/// End the call's media.
	Close,
}

impl LiveAsk {
	/// Which query it is, as its answer names it.
	#[must_use]
	pub const fn op(&self) -> LiveOp {
		match self {
			Self::Offer => LiveOp::Offer,
			Self::Answer { .. } => LiveOp::Answer,
			Self::Mute { .. } => LiveOp::Mute,
			Self::Close => LiveOp::Close,
		}
	}
}

/// Which live audio query a [`Request::LiveReply`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveOp {
	/// `live-offer`.
	Offer,
	/// `live-answer`.
	Answer,
	/// `live-mute`.
	Mute,
	/// `live-close`.
	Close,
}

impl LiveOp {
	/// The query's TSP name, which its `r` repeats.
	#[must_use]
	pub const fn name(self) -> &'static str {
		match self {
			Self::Offer => "live-offer",
			Self::Answer => "live-answer",
			Self::Mute => "live-mute",
			Self::Close => "live-close",
		}
	}
}

/// What the viewer hosting a live audio call tells the pane's program
/// ([`Request::LiveEvent`]).
#[derive(Clone, Debug, PartialEq)]
pub enum LiveEvent {
	/// The microphone's and speaker's RMS levels in `[0, 1]` (TSP
	/// `live-levels`), at most 20 a second.
	Levels {
		/// The microphone's.
		input:  f32,
		/// The speaker's.
		output: f32,
	},
	/// The call's media ended on its own: its peer failed (TSP
	/// `live-ended`).
	Ended {
		/// Why.
		error: Option<String>,
	},
}

/// What a [`Request::Record`] does to a pane's recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordAction {
	/// Starts one, `title` in the clip's header; refused while the pane is
	/// recorded already.
	Start {
		/// The clip's title (the pane's, as the window shows it).
		title: String,
	},
	/// Stops taking output and the clock.
	Pause,
	/// Takes them again, from a fresh keyframe.
	Resume,
	/// Ends it: the window gets the clip ([`Reply::Recorded`]).
	Stop,
	/// Ends it, throwing it away.
	Discard,
}

/// Where a recording is ([`RecordState`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordPhase {
	/// Taking output.
	Recording,
	/// Paused: neither output nor time goes in.
	Paused,
	/// It reached the clip's limits and takes nothing more; it waits to be
	/// stopped.
	Full,
}

/// A pane's recording as windows hear it ([`Reply::Recording`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordState {
	/// Where it is.
	pub phase:      RecordPhase,
	/// Its length as the reply was sent, paused time left out: while
	/// [`RecordPhase::Recording`] it grows with the hearer's clock from then.
	pub elapsed_ms: u64,
}

/// When a [`Request::Wait`] is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Until {
	/// The program exited (the answer carries its status).
	Exit,
	/// The shell shows its prompt (shell integration marks it).
	Prompt,
	/// The program wrote nothing for this many milliseconds.
	Idle(u32),
}

/// A set of [`Event`] kinds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Events(pub(super) u32);

impl Events {
	/// Every kind.
	pub const ALL: Self = Self((1 << 13) - 1);
	/// The name of every kind at once.
	const ALL_NAME: &str = "all";
	/// [`Event::Bell`].
	pub const BELL: Self = Self(1 << 9);
	/// [`Event::ClientConnected`].
	pub const CLIENT_CONNECTED: Self = Self(1);
	/// [`Event::ClientLeft`].
	pub const CLIENT_LEFT: Self = Self(1 << 1);
	/// [`Event::CwdChanged`].
	pub const CWD_CHANGED: Self = Self(1 << 8);
	/// [`Event::LayoutChanged`].
	pub const LAYOUT_CHANGED: Self = Self(1 << 6);
	/// Every kind with its name, as [`Event`] serializes it.
	const NAMED: [(&str, Self); 13] = [
		("client_connected", Self::CLIENT_CONNECTED),
		("client_left", Self::CLIENT_LEFT),
		("pane_spawned", Self::PANE_SPAWNED),
		("pane_resized", Self::PANE_RESIZED),
		("pane_closed", Self::PANE_CLOSED),
		("pane_exited", Self::PANE_EXITED),
		("layout_changed", Self::LAYOUT_CHANGED),
		("title_changed", Self::TITLE_CHANGED),
		("cwd_changed", Self::CWD_CHANGED),
		("bell", Self::BELL),
		("pane_hibernated", Self::PANE_HIBERNATED),
		("pane_woke", Self::PANE_WOKE),
		("status_changed", Self::STATUS_CHANGED),
	];
	/// No kind.
	pub const NONE: Self = Self(0);
	/// [`Event::PaneClosed`].
	pub const PANE_CLOSED: Self = Self(1 << 4);
	/// [`Event::PaneExited`].
	pub const PANE_EXITED: Self = Self(1 << 5);
	/// [`Event::PaneHibernated`].
	pub const PANE_HIBERNATED: Self = Self(1 << 10);
	/// [`Event::PaneResized`].
	pub const PANE_RESIZED: Self = Self(1 << 3);
	/// [`Event::PaneSpawned`].
	pub const PANE_SPAWNED: Self = Self(1 << 2);
	/// [`Event::PaneWoke`].
	pub const PANE_WOKE: Self = Self(1 << 11);
	/// [`Event::StatusChanged`].
	pub const STATUS_CHANGED: Self = Self(1 << 12);
	/// [`Event::TitleChanged`].
	pub const TITLE_CHANGED: Self = Self(1 << 7);

	/// The kind called `name` (`pane_exited`), or every kind for `all`.
	pub fn named(name: &str) -> Option<Self> {
		if name == Self::ALL_NAME {
			return Some(Self::ALL);
		}
		Self::NAMED
			.iter()
			.find(|(n, _)| *n == name)
			.map(|&(_, kind)| kind)
	}

	/// Every name [`Self::named`] takes, `all` first (`tern events
	/// --filter` completes them).
	#[cfg(desktop)]
	pub(crate) fn names() -> impl Iterator<Item = &'static str> {
		std::iter::once(Self::ALL_NAME).chain(Self::NAMED.iter().map(|(name, _)| *name))
	}

	/// Whether every kind of `other` is in the set.
	pub const fn contains(self, other: Self) -> bool {
		self.0 & other.0 == other.0
	}

	/// The set with the kinds of `other` added.
	#[must_use]
	pub const fn with(self, other: Self) -> Self {
		Self(self.0 | other.0)
	}

	/// Whether the set is empty.
	pub const fn is_empty(self) -> bool {
		self.0 == 0
	}
}

/// News a subscribed client hears ([`Request::Subscribe`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
	/// A client said hello.
	ClientConnected(ClientInfo),
	/// A client that had said hello disconnected.
	ClientLeft(ClientInfo),
	/// Client `by` started pane `pane`.
	PaneSpawned {
		/// The pane.
		pane: u64,
		/// The client's connection id.
		by:   u64,
	},
	/// Pane `pane`'s terminal changed size.
	PaneResized {
		/// The pane.
		pane: u64,
		/// Columns.
		cols: u16,
		/// Rows.
		rows: u16,
	},
	/// Client `by` killed pane `pane`.
	PaneClosed {
		/// The pane.
		pane: u64,
		/// The client's connection id.
		by:   u64,
	},
	/// Pane `pane`'s program exited.
	PaneExited {
		/// The pane.
		pane:   u64,
		/// Its exit status.
		status: i32,
	},
	/// Client `by` published a new structure.
	LayoutChanged {
		/// The client's connection id.
		by: u64,
	},
	/// Pane `pane`'s program set its title.
	TitleChanged {
		/// The pane.
		pane:  u64,
		/// The title.
		title: String,
	},
	/// Pane `pane`'s shell reported its directory (empty: cleared), the
	/// program of a pane running a command, whose shell reports none (an
	/// agent), moved to another, or a tmux client in front of its shell
	/// shows a tmux pane working in another (`followed`).
	CwdChanged {
		/// The pane.
		pane:     u64,
		/// The directory.
		cwd:      String,
		/// The daemon followed a tmux client in front of the shell into
		/// the directory of the tmux pane it shows, or back to the shell's
		/// own once it left: windows take it over the shell's report.
		followed: bool,
	},
	/// Pane `pane`'s program rang the bell.
	Bell {
		/// The pane.
		pane: u64,
	},
	/// Pane `pane` went to sleep: its program stopped and its surface is
	/// on disk.
	PaneHibernated {
		/// The pane.
		pane: u64,
	},
	/// Pane `pane` woke from sleep.
	PaneWoke {
		/// The pane.
		pane: u64,
	},
	/// The state of pane `pane`'s program status reports (OSC 7501, or the
	/// progress standing in for them) changed; its notifications do not
	/// count. A new subscriber hears first how every running pane stands.
	StatusChanged {
		/// The pane.
		pane:  u64,
		/// The state its most urgent report is in now; serialized as an
		/// agent's `state` and the `outcome` of finished work.
		#[serde(flatten, serialize_with = "agent_state")]
		state: AttentionState,
	},
}

impl Event {
	/// Its kind, for matching a subscription.
	pub const fn kind(&self) -> Events {
		match self {
			Self::ClientConnected(_) => Events::CLIENT_CONNECTED,
			Self::ClientLeft(_) => Events::CLIENT_LEFT,
			Self::PaneSpawned { .. } => Events::PANE_SPAWNED,
			Self::PaneResized { .. } => Events::PANE_RESIZED,
			Self::PaneClosed { .. } => Events::PANE_CLOSED,
			Self::PaneExited { .. } => Events::PANE_EXITED,
			Self::LayoutChanged { .. } => Events::LAYOUT_CHANGED,
			Self::TitleChanged { .. } => Events::TITLE_CHANGED,
			Self::CwdChanged { .. } => Events::CWD_CHANGED,
			Self::Bell { .. } => Events::BELL,
			Self::PaneHibernated { .. } => Events::PANE_HIBERNATED,
			Self::PaneWoke { .. } => Events::PANE_WOKE,
			Self::StatusChanged { .. } => Events::STATUS_CHANGED,
		}
	}
}

/// What runs in a daemon ([`Reply::Inspect`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inspect {
	/// The sessions, tabs and splits as a window last published them.
	#[serde(serialize_with = "raw_json")]
	pub layout:   Option<String>,
	/// Every pane.
	pub panes:    Vec<PaneInfo>,
	/// Every client that said hello.
	pub clients:  Vec<ClientInfo>,
	/// The revision of `layout`, which changes with each structure the
	/// daemon takes for the window key, one it keeps nothing of included:
	/// the `base` of a [`Request::SwapLayout`] editing it. 0: none taken
	/// yet, or a daemon before [`SWAP_LEVEL`].
	pub revision: u64,
}

/// One pane in an [`Inspect`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PaneInfo {
	/// The pane.
	pub pane:             u64,
	/// The program it runs.
	pub program:          String,
	/// Its arguments.
	pub args:             Vec<String>,
	/// Its working directory: the last its shell reported, else where it
	/// started.
	pub cwd:              String,
	/// Columns.
	pub cols:             u16,
	/// Rows.
	pub rows:             u16,
	/// Pixel width of its grid (0: never reported).
	pub width:            u16,
	/// Pixel height of its grid (0: never reported).
	pub height:           u16,
	/// Its program's exit status, once it exited.
	pub exited:           Option<i32>,
	/// Who started it.
	pub identity:         Identity,
	/// It stays after its program exits ([`Request::SetKeepOpen`]).
	pub keep_open:        bool,
	/// The title its program set.
	pub title:            String,
	/// `cwd` is where the tmux pane a tmux client in front of its shell
	/// shows works ([`Event::CwdChanged`]'s `followed`).
	pub followed:         bool,
	/// The session file the omp it runs reported (`omp_session_file`);
	/// `None` from daemons that don't say.
	pub omp_session_file: Option<String>,
	/// The `<agent>:<session>` the `tern acp` chat it runs reported
	/// (`tern_acp_session`); `None` from daemons that don't say.
	pub acp_session:      Option<String>,
	/// Milliseconds since its program last wrote output (0 from daemons that
	/// don't say).
	pub quiet_ms:         u64,
	/// Its program says it is mid-work (OSC 7501 working or blocked).
	pub working:          bool,
	/// It sleeps: its program stopped and its surface lives on disk
	/// ([`Request::Hibernate`]).
	pub hibernated:       bool,
	/// It is pinned awake: hibernation passes it by
	/// ([`Request::SetKeepAwake`]).
	pub keep_awake:       bool,
	/// The daemon can stop and resume its program ([`HIBERNATE_LEVEL`]).
	pub can_sleep:        bool,
	/// No question of its program waits for an answer: it asks nothing, or
	/// its user acted in it a moment ago and it did not ask anew. `false`
	/// from daemons that don't say and while it sleeps.
	#[serde(skip)]
	pub settled:          bool,
}

/// One chunk matching a [`Request::SurfaceSearch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceSearchHit {
	/// The chunk's index in its snapshot.
	pub chunk:    u32,
	/// The surface block the matches are in.
	pub block_id: String,
	/// How many matches it holds.
	pub count:    u32,
}

/// What a tmux client running in a pane shows ([`Reply::Tmux`]).
///
/// Its tmux server told the daemon: the session's windows for a native
/// status line, and where the visible tmux panes whose programs speak TSP
/// sit in the client. Each of those is mirrored by a daemon pane of its own,
/// which the window draws over the tmux client's grid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TmuxView {
	/// The session's name.
	pub session:     String,
	/// The session's windows, in index order.
	pub windows:     Vec<TmuxWindow>,
	/// The client's width in cells.
	pub cols:        u16,
	/// The client's height in cells, the status line included: while the
	/// pane's grid has another size (a resize on its way), nothing lines up.
	pub rows:        u16,
	/// Rows tmux's status line takes (0: `status off`).
	pub status_rows: u16,
	/// The status line is at the top (`status-position top`).
	pub status_top:  bool,
	/// The visible tmux panes of the current window whose programs speak
	/// TSP.
	pub overlays:    Vec<TmuxOverlay>,
	/// Every daemon pane mirroring a TSP program's tmux pane in the session,
	/// shown or not (another window, a zoom, copy mode): a window keeps its
	/// mirror of each while it is listed, so showing it again needs no new
	/// snapshot. [`Self::overlays`] name only these.
	pub mirrors:     Vec<u64>,
}

/// The tmux session a `tmux -CC` client in a pane controls
/// ([`Reply::TmuxCc`]): each window a tab, each of its panes a daemon pane
/// of its own fed what the tmux pane writes, whose keys go to the tmux pane.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TmuxCcView {
	/// Its windows, in index order.
	pub windows: Vec<TmuxCcWindow>,
}

/// A window of a session a `tmux -CC` client controls: a tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TmuxCcWindow {
	/// Its `@` number.
	pub id:     u32,
	/// Its name.
	pub name:   String,
	/// It is the session's current window.
	pub active: bool,
	/// One pane is zoomed to the whole window: the others' places are not
	/// where they will be.
	pub zoomed: bool,
	/// Its panes, each where it sits in the window.
	pub panes:  Vec<TmuxCcPane>,
}

/// A pane of a window a `tmux -CC` client controls, shown by daemon pane
/// [`Self::pane`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TmuxCcPane {
	/// The daemon pane showing it.
	pub pane:   u64,
	/// Its first column in the window.
	pub left:   u16,
	/// Its first row in the window.
	pub top:    u16,
	/// Its width in cells.
	pub cols:   u16,
	/// Its height in cells.
	pub rows:   u16,
	/// It is its window's active pane.
	pub active: bool,
}

/// A tmux window as a status line lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TmuxWindow {
	/// Its `@` number.
	pub id:     u32,
	/// Its index in the session.
	pub index:  u32,
	/// Its name.
	pub name:   String,
	/// It is the session's current window.
	pub active: bool,
	/// tmux's `window_flags` (`*` current, `-` last, `#` activity, `!`
	/// bell, `~` silence, `M` marked, `Z` zoomed).
	pub flags:  String,
}

/// A tmux pane mirrored by daemon pane [`Self::pane`]: where it sits in the
/// tmux client's grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TmuxOverlay {
	/// The daemon pane mirroring it.
	pub pane:   u64,
	/// Its first column in the client.
	pub col:    u16,
	/// Its first row in the client (the status line above counted).
	pub row:    u16,
	/// Its width in cells.
	pub cols:   u16,
	/// Its height in cells.
	pub rows:   u16,
	/// It is its window's active pane: the tmux client's keys reach its
	/// program.
	pub active: bool,
}

/// Who else views a window's sessions ([`Reply::Viewers`]), each named as
/// its daemon knows the person behind it; an empty name is a window of the
/// daemon's own user, or a person it has no name for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Viewers {
	/// Those whose window keeps the programs running once this one closes
	/// for good ([`Request::CloseWindow`]); empty: they end.
	pub keeping: Vec<String>,
	/// Those with a pane of it on screen who keep nothing (phones, which
	/// show every window): they lose what ends.
	pub losing:  Vec<String>,
}

/// What a daemon's panes ask of their user and who looks at them
/// ([`Reply::Attention`]): what a tray icon or a phone's notifications
/// show without a window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
	/// Every pane of every window key, by id (tmux mirrors aside).
	pub panes:    Vec<PaneSummary>,
	/// How many panes' programs still run.
	pub running:  u32,
	/// How many panes are [`AttentionState::Working`].
	pub working:  u32,
	/// How many panes are [`AttentionState::Waiting`].
	pub waiting:  u32,
	/// The window keys a window shows, in order (empty: the first
	/// window's).
	pub attached: Vec<String>,
	/// The window keys whose structure the daemon keeps while no window
	/// shows them, in order; never the quick terminal's
	/// (`daemon::QUICK_WINDOW`, from [`QUICK_LEVEL`]).
	pub kept:     Vec<String>,
	/// The windows attached, by connection id; scripts are not listed.
	pub clients:  Vec<ClientSummary>,
	/// The executable the daemon started from changed on disk since (an
	/// update is installed): [`Request::Restart`] has it become that build
	/// ([`TRAY_LEVEL`]).
	pub outdated: bool,
}

/// One pane in a [`Summary`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneSummary {
	/// The pane.
	pub pane:     u64,
	/// The window key whose windows show it.
	pub window:   String,
	/// What to call it: the title its program set, else its program's
	/// name.
	pub label:    String,
	/// The program it runs.
	pub program:  String,
	/// Its working directory ([`PaneInfo::cwd`]).
	pub cwd:      String,
	/// What its program is doing.
	pub state:    AttentionState,
	/// What its program said of that state: its status report's `msg`
	/// (OSC 7501), or the notification it waits with; empty when it said
	/// nothing.
	pub message:  String,
	/// Milliseconds since it entered `state`.
	pub state_ms: u64,
	/// The structured approval it waits on, while it waits on one.
	pub approval: Option<Approval>,
	/// An attached window shows it now ([`Request::Shown`]; never for a
	/// window before [`PULL_LEVEL`], which does not say).
	pub shown:    bool,
}

/// One attached window in a [`Summary`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientSummary {
	/// Its connection id ([`ClientInfo::conn`]).
	pub conn:    u64,
	/// What it is: [`ClientKind::Window`] on the daemon's machine,
	/// [`ClientKind::Remote`] on another.
	pub kind:    ClientKind,
	/// The window key it shows.
	pub window:  String,
	/// It is the window focused last ([`Request::Focus`]).
	pub focused: bool,
	/// Who a [`ClientKind::Remote`] one is, as the network service
	/// verified it (its identity chain spelled out); `None` for a window on
	/// the daemon's machine.
	pub label:   Option<String>,
}

/// One client in an [`Inspect`] or a client [`Event`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClientInfo {
	/// Its connection id (a new one each time it connects).
	pub conn:     u64,
	/// The window key it shows or scripts (empty: the first window), as
	/// `--window` takes it; `None` from a daemon that does not say.
	pub window:   Option<String>,
	/// Who it is.
	pub identity: Identity,
	/// What it is.
	pub kind:     ClientKind,
	/// When it said hello, in milliseconds since the Unix epoch.
	pub since:    u64,
	/// Whether the connection can take relayed control lines at inspection.
	pub controls: bool,
}

/// A pane's processes ([`Reply::Process`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProcessInfo {
	/// The pane.
	pub pane:       u64,
	/// The program the pane started (`None` once it exited).
	pub child:      Option<Proc>,
	/// The terminal's foreground process group (on Windows, which has none,
	/// the process in front: the program's newest descendant).
	pub group:      Option<u32>,
	/// That group's leader: the job running in front, or the shell itself
	/// at its prompt.
	pub foreground: Option<Proc>,
}

/// One process in a [`ProcessInfo`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Proc {
	/// Its id.
	pub pid:  u32,
	/// Its name (the executable's).
	pub name: String,
	/// Its arguments, the program first (empty when unreadable).
	pub argv: Vec<String>,
	/// Its working directory, when readable.
	pub cwd:  Option<String>,
}

/// Serializes a status as the `state` an agent has
/// ([`AttentionState::agent_state`]), with the `outcome` it ended work with.
#[allow(
	clippy::trivially_copy_pass_by_ref,
	reason = "serde's `serialize_with` passes the field by reference"
)]
fn agent_state<S: Serializer>(state: &AttentionState, s: S) -> Result<S::Ok, S::Error> {
	#[derive(Serialize)]
	struct Stands {
		state:   &'static str,
		#[serde(skip_serializing_if = "Option::is_none")]
		outcome: Option<&'static str>,
	}
	Stands { state: state.agent_state(), outcome: state.outcome() }.serialize(s)
}

/// Serializes published structure JSON as JSON rather than as a string.
#[allow(clippy::ref_option, reason = "serde's `serialize_with` passes the field by reference")]
pub(super) fn raw_json<S: Serializer>(json: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
	json
		.as_deref()
		.and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
		.serialize(s)
}

/// The key called `name`: a character (`a`, `/`), or a key by its name,
/// any case (`Enter`, `Escape`, `Tab`, `Backspace`, `Insert`, `Delete`,
/// arrows as `Up` or `ArrowUp`, `Home`, `End`, `PageUp`, `PageDown`,
/// `Space`, `Menu`, `F1`…`F35`).
pub fn key_named(name: &str) -> Option<Key> {
	let key = match name.to_ascii_lowercase().as_str() {
		"enter" | "return" => Key::Enter,
		"escape" | "esc" => Key::Escape,
		"tab" => Key::Tab,
		"backspace" => Key::Backspace,
		"insert" => Key::Insert,
		"delete" | "del" => Key::Delete,
		"left" | "arrowleft" => Key::Left,
		"right" | "arrowright" => Key::Right,
		"up" | "arrowup" => Key::Up,
		"down" | "arrowdown" => Key::Down,
		"home" => Key::Home,
		"end" => Key::End,
		"pageup" => Key::PageUp,
		"pagedown" => Key::PageDown,
		"space" => Key::Char(' '),
		"menu" => Key::Menu,
		f if f.len() > 1
			&& let Some(n) = f.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
			&& (1..=35).contains(&n) =>
		{
			Key::F(n)
		},
		_ => {
			let mut chars = name.chars();
			let ch = chars.next()?;
			if chars.next().is_some() {
				return None;
			}
			Key::Char(ch)
		},
	};
	Some(key)
}

/// A Playwright-style combo (`Ctrl+c`, `Shift+Up`, `Meta+k`, `A`, `+`) as a key
/// and modifiers.
///
/// The key name and modifiers a [`Request::Key`] carries; an uppercase
/// letter is its lowercase key with Shift. `None` when a modifier or the key
/// is unknown.
pub fn parse_combo(combo: &str) -> Option<(String, Mods)> {
	let (head, name) = match combo.rsplit_once('+') {
		// `+` itself as the key (`Ctrl++` or `+`).
		Some((head, "")) => (head.strip_suffix('+').unwrap_or(head), "+"),
		Some((head, name)) => (head, name),
		None => ("", combo),
	};
	let mut mods = parse_mods(head)?;
	let name = match key_named(name)? {
		Key::Char(ch) if ch.is_uppercase() => {
			mods |= Mods::SHIFT;
			ch.to_lowercase().collect()
		},
		_ => name.to_owned(),
	};
	Some((name, mods))
}

/// Modifiers joined by `+` (`Ctrl+Shift`, any case; empty: none), as
/// [`parse_combo`] reads them; `None` when one is unknown.
pub fn parse_mods(names: &str) -> Option<Mods> {
	let mut mods = Mods::EMPTY;
	for part in names.split('+').filter(|p| !p.is_empty()) {
		mods |= match part.to_ascii_lowercase().as_str() {
			"meta" | "cmd" | "command" | "super" => Mods::SUPER,
			"ctrl" | "control" => Mods::CTRL,
			"alt" | "option" | "opt" => Mods::ALT,
			"shift" => Mods::SHIFT,
			"hyper" => Mods::HYPER,
			_ => return None,
		};
	}
	Some(mods)
}

/// What a [`Request::Wait`] waits for, by name: `exit`, `prompt` or
/// `idle=MS`.
pub fn until_named(word: &str) -> Option<Until> {
	match word {
		"exit" => Some(Until::Exit),
		"prompt" => Some(Until::Prompt),
		_ => word
			.strip_prefix("idle=")
			.and_then(|ms| ms.parse().ok())
			.map(Until::Idle),
	}
}

/// A pointer action by name: `press`, `release` or `move`.
pub fn mouse_action_named(name: &str) -> Option<MouseAction> {
	match name {
		"press" => Some(MouseAction::Press),
		"release" => Some(MouseAction::Release),
		"move" => Some(MouseAction::Motion),
		_ => None,
	}
}

/// A mouse button by name, any case: `left`, `middle`, `right`,
/// `wheel-up`, `wheel-down`, `wheel-left`, `wheel-right`.
pub fn mouse_button_named(name: &str) -> Option<MouseButton> {
	Some(match name.to_ascii_lowercase().as_str() {
		"left" => MouseButton::Left,
		"middle" => MouseButton::Middle,
		"right" => MouseButton::Right,
		"wheel-up" => MouseButton::WheelUp,
		"wheel-down" => MouseButton::WheelDown,
		"wheel-left" => MouseButton::WheelLeft,
		"wheel-right" => MouseButton::WheelRight,
		_ => return None,
	})
}

/// How much of a directory a [`Request::ListDir`] wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
	/// Its children, directories first (`browse::children`).
	Children {
		/// Hidden entries too.
		hidden: bool,
	},
	/// The tree below it, breadth-first, as `browse::Walk` bounds it
	/// (gitignore, `MAX_DEPTH`, `MAX_ENTRIES`, no hidden entries).
	Tree,
}

/// How to start a pane's program (not `Eq`: its theme is not).
#[derive(Clone, Debug, PartialEq)]
pub struct Spawn {
	/// The pane id (the window allocates it from its id block).
	pub pane:      u64,
	/// Working directory.
	///
	/// With [`Self::folder_of`], this is `"~"` for older daemons.
	pub cwd:       String,
	/// The program; empty for the daemon's machine's shell (its Shell
	/// setting, else `$SHELL` as the daemon sees it, run with the login
	/// flag).
	pub program:   String,
	/// Its arguments.
	pub args:      Vec<String>,
	/// Initial columns.
	pub cols:      u16,
	/// Initial rows.
	pub rows:      u16,
	/// The colors it starts with; `None`: the daemon's current colors (a
	/// restored or script-started pane). Boxed: a request is otherwise a
	/// few words.
	pub theme:     Option<Box<Theme>>,
	/// The pane stays after its program exits ([`Request::SetKeepOpen`]).
	pub keep_open: bool,
	/// A shell whose zsh runs powerlevel10k draws its prompt as a native bar
	/// in this look (the window's Native prompt setting); `None`: p10k draws
	/// as usual.
	pub prompt:    Option<PromptStyle>,
	/// A plugin block type to run instead of a program; when set,
	/// `program` and `args` are ignored.
	pub plugin:    Option<PluginLaunch>,
	/// Its tab's resource ceilings: the program runs in the tab's sandbox
	/// ([`crate::limits`]); `None`: unconfined.
	pub limits:    Option<TabLimits>,
	/// The block closed with its tab that this one reopens, or, in a
	/// [`Request::RestartPane`], the pane itself: the daemon starts it as a
	/// restart would bring that block back, resuming the chat or program it
	/// ran when [`Request::Kill`] closed it, or runs now; `None`, or a block
	/// the daemon no longer keeps: the program afresh.
	pub reopens:   Option<u64>,
	/// The target host's local Session id whose saved Start folder to use.
	pub folder_of: Option<u64>,
}
