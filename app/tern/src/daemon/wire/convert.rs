//! Protobuf conversions for the shared value types.

use super::*;

/// Mouse buttons by their value on the wire ([`request::MouseButton`],
/// `MOUSE_BUTTON_NONE` left out).
pub(super) const BUTTONS: [(MouseButton, request::MouseButton); 11] = [
	(MouseButton::Left, request::MouseButton::Left),
	(MouseButton::Middle, request::MouseButton::Middle),
	(MouseButton::Right, request::MouseButton::Right),
	(MouseButton::WheelUp, request::MouseButton::WheelUp),
	(MouseButton::WheelDown, request::MouseButton::WheelDown),
	(MouseButton::WheelLeft, request::MouseButton::WheelLeft),
	(MouseButton::WheelRight, request::MouseButton::WheelRight),
	(MouseButton::Button8, request::MouseButton::MouseButton8),
	(MouseButton::Button9, request::MouseButton::MouseButton9),
	(MouseButton::Button10, request::MouseButton::MouseButton10),
	(MouseButton::Button11, request::MouseButton::MouseButton11),
];

/// `button`'s value on the wire (`MOUSE_BUTTON_NONE` for none).
pub(super) fn button_code(button: Option<MouseButton>) -> i32 {
	button
		.and_then(|button| BUTTONS.iter().find(|&&(b, _)| b == button))
		.map_or(request::MouseButton::None, |&(_, code)| code) as i32
}

/// The button of wire value `code`: `None` for `MOUSE_BUTTON_NONE`,
/// `Unknown` past this build's buttons.
pub(super) fn button_of(code: i32) -> Result<Option<MouseButton>, DecodeError> {
	let code = request::MouseButton::try_from(code).map_err(|_| DecodeError::Unknown)?;
	Ok(BUTTONS.iter().find(|&&(_, c)| c == code).map(|&(b, _)| b))
}

/// The enum value `v` names: `Unknown` past this build's schema,
/// `Malformed` for `unspecified`, which no sender means.
pub(super) fn enum_of<E: TryFrom<i32> + PartialEq>(
	v: i32,
	unspecified: E,
) -> Result<E, DecodeError> {
	let value = E::try_from(v).map_err(|_| DecodeError::Unknown)?;
	if value == unspecified {
		return Err(DecodeError::Malformed);
	}
	Ok(value)
}

impl From<&TmuxView> for reply::TmuxView {
	fn from(view: &TmuxView) -> Self {
		Self {
			session:     view.session.clone(),
			windows:     view
				.windows
				.iter()
				.map(|w| reply::TmuxWindow {
					id:     w.id,
					index:  w.index,
					name:   w.name.clone(),
					active: w.active,
					flags:  w.flags.clone(),
				})
				.collect(),
			cols:        u32::from(view.cols),
			rows:        u32::from(view.rows),
			status_rows: u32::from(view.status_rows),
			status_top:  view.status_top,
			overlays:    view
				.overlays
				.iter()
				.map(|o| reply::TmuxOverlay {
					pane:   o.pane,
					col:    u32::from(o.col),
					row:    u32::from(o.row),
					cols:   u32::from(o.cols),
					rows:   u32::from(o.rows),
					active: o.active,
				})
				.collect(),
			mirrors:     view.mirrors.clone(),
		}
	}
}

impl TryFrom<reply::TmuxView> for TmuxView {
	type Error = DecodeError;

	fn try_from(m: reply::TmuxView) -> Result<Self, DecodeError> {
		Ok(Self {
			session:     m.session,
			windows:     m
				.windows
				.into_iter()
				.map(|w| TmuxWindow {
					id:     w.id,
					index:  w.index,
					name:   w.name,
					active: w.active,
					flags:  w.flags,
				})
				.collect(),
			cols:        u16_of(m.cols)?,
			rows:        u16_of(m.rows)?,
			status_rows: u16_of(m.status_rows)?,
			status_top:  m.status_top,
			overlays:    m
				.overlays
				.into_iter()
				.map(|o| {
					Ok(TmuxOverlay {
						pane:   o.pane,
						col:    u16_of(o.col)?,
						row:    u16_of(o.row)?,
						cols:   u16_of(o.cols)?,
						rows:   u16_of(o.rows)?,
						active: o.active,
					})
				})
				.collect::<Result<_, DecodeError>>()?,
			mirrors:     m.mirrors,
		})
	}
}

/// A `u32` the schema carries for a domain `u16`.
pub(super) fn u16_of(v: u32) -> Result<u16, DecodeError> {
	u16::try_from(v).map_err(|_| DecodeError::Malformed)
}

/// A Files tree payload's error as the frame's: a broken sender stays
/// broken, a newer one's unknown message is ignored.
pub(super) const fn files_error(error: stencil_files::proto::DecodeError) -> DecodeError {
	match error {
		stencil_files::proto::DecodeError::Malformed => DecodeError::Malformed,
		stencil_files::proto::DecodeError::Unknown => DecodeError::Unknown,
	}
}

/// A screen sharing payload's error as the frame's, as [`files_error`].
pub(super) const fn screen_error(error: stencil_screen::proto::DecodeError) -> DecodeError {
	match error {
		stencil_screen::proto::DecodeError::Malformed => DecodeError::Malformed,
		stencil_screen::proto::DecodeError::Unknown => DecodeError::Unknown,
	}
}

/// A `u32` the schema carries for [`Mods`] bits.
pub(super) fn mods_of(v: u32) -> Result<Mods, DecodeError> {
	u8::try_from(v)
		.map(Mods::from_bits)
		.map_err(|_| DecodeError::Malformed)
}

/// `kind` on the wire.
pub(super) const fn client_kind_code(kind: ClientKind) -> i32 {
	match kind {
		ClientKind::Window => pb::ClientKind::Window as i32,
		ClientKind::Cli => pb::ClientKind::Cli as i32,
		ClientKind::Remote => pb::ClientKind::Remote as i32,
		ClientKind::Tray => pb::ClientKind::Tray as i32,
	}
}

/// The client kind of wire value `v`.
pub(super) fn client_kind_of(v: i32) -> Result<ClientKind, DecodeError> {
	Ok(match enum_of(v, pb::ClientKind::Unspecified)? {
		pb::ClientKind::Window => ClientKind::Window,
		pb::ClientKind::Cli => ClientKind::Cli,
		pb::ClientKind::Remote | pb::ClientKind::Unspecified => ClientKind::Remote,
		pb::ClientKind::Tray => ClientKind::Tray,
	})
}

/// `op` on the wire.
pub(super) const fn live_op_code(op: LiveOp) -> i32 {
	match op {
		LiveOp::Offer => pb::LiveOp::Offer as i32,
		LiveOp::Answer => pb::LiveOp::Answer as i32,
		LiveOp::Mute => pb::LiveOp::Mute as i32,
		LiveOp::Close => pb::LiveOp::Close as i32,
	}
}

/// The live audio query of wire value `v`.
pub(super) fn live_op_of(v: i32) -> Result<LiveOp, DecodeError> {
	Ok(match enum_of(v, pb::LiveOp::Unspecified)? {
		pb::LiveOp::Offer => LiveOp::Offer,
		pb::LiveOp::Answer => LiveOp::Answer,
		pb::LiveOp::Mute => LiveOp::Mute,
		pb::LiveOp::Close | pb::LiveOp::Unspecified => LiveOp::Close,
	})
}

impl From<&Show> for pb::Show {
	fn from(show: &Show) -> Self {
		use pb::show::What;
		let what = match show {
			Show::Front => What::Front(pb::show::Front {}),
			Show::Toggle => What::Toggle(pb::show::Toggle {}),
			&Show::Pane(pane) => What::Pane(pb::show::Pane { pane }),
			Show::NewWindow => What::NewWindow(pb::show::NewWindow {}),
			Show::Window(key) => What::Window(pb::show::Window { key: key.clone() }),
			Show::Settings => What::Settings(pb::show::Settings {}),
			Show::Pairing => What::Pairing(pb::show::Pairing {}),
			Show::Quick => What::Quick(pb::show::Quick {}),
		};
		Self { what: Some(what) }
	}
}

impl From<&Stop> for reply::shutdown::Outcome {
	fn from(stop: &Stop) -> Self {
		use reply::shutdown::{Confirm, Refused, Stopping};
		match stop {
			&Stop::Stopping { programs, working } => Self::Stopping(Stopping { programs, working }),
			&Stop::Confirm { programs, working } => Self::Confirm(Confirm { programs, working }),
			Stop::Refused { reason } => Self::Refused(Refused { reason: reason.clone() }),
		}
	}
}

impl From<reply::shutdown::Outcome> for Stop {
	fn from(outcome: reply::shutdown::Outcome) -> Self {
		use reply::shutdown::Outcome;
		match outcome {
			Outcome::Stopping(m) => Self::Stopping { programs: m.programs, working: m.working },
			Outcome::Confirm(m) => Self::Confirm { programs: m.programs, working: m.working },
			Outcome::Refused(m) => Self::Refused { reason: m.reason },
		}
	}
}

/// What message `show` asks to be shown: `Malformed` when it is missing,
/// `Unknown` when a newer build's.
pub(super) fn show_of(show: Option<pb::Show>) -> Result<Show, DecodeError> {
	use pb::show::What;
	let what = show
		.ok_or(DecodeError::Malformed)?
		.what
		.ok_or(DecodeError::Unknown)?;
	Ok(match what {
		What::Front(_) => Show::Front,
		What::Toggle(_) => Show::Toggle,
		What::Pane(m) => Show::Pane(m.pane),
		What::NewWindow(_) => Show::NewWindow,
		What::Window(m) => Show::Window(m.key),
		What::Settings(_) => Show::Settings,
		What::Pairing(_) => Show::Pairing,
		What::Quick(_) => Show::Quick,
	})
}

/// The identity a message requires; `Malformed` when it is missing.
pub(super) fn identity_of(identity: Option<pb::Identity>) -> Result<Identity, DecodeError> {
	identity.ok_or(DecodeError::Malformed)?.try_into()
}

/// A native prompt style by name, as the schema carries it.
pub(super) fn prompt_code(style: PromptStyle) -> String {
	style.name().to_owned()
}

/// The prompt style called `name`; one this build does not know is the
/// default style.
pub(super) fn prompt_of(name: &str) -> PromptStyle {
	PromptStyle::parse(name).unwrap_or_default()
}

/// `value` as the JSON a schema string carries.
pub(super) fn json_of(value: &impl Serialize) -> String {
	serde_json::to_string(value).unwrap_or_default()
}

/// The value a schema string's JSON holds; fields it lacks are their
/// defaults, fields this build does not know are skipped.
///
/// # Errors
/// [`DecodeError::Malformed`] for a string that is not such JSON.
pub(super) fn from_json<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, DecodeError> {
	serde_json::from_str(json).map_err(|_| DecodeError::Malformed)
}

/// A nested message with an encoding of its own, as bytes.
pub(super) fn nested(encode: impl FnOnce(&mut Vec<u8>)) -> Bytes {
	let mut out = Vec::new();
	encode(&mut out);
	Bytes::from(out)
}

impl From<Method> for pb::Method {
	fn from(method: Method) -> Self {
		match method {
			Method::Local => Self::Local,
			Method::SshKey => Self::SshKey,
			Method::Tailscale => Self::Tailscale,
		}
	}
}

/// How a hop was verified.
pub(super) fn method_of(v: i32) -> Result<Method, DecodeError> {
	Ok(match enum_of(v, pb::Method::Unspecified)? {
		pb::Method::Local => Method::Local,
		pb::Method::SshKey => Method::SshKey,
		pb::Method::Tailscale | pb::Method::Unspecified => Method::Tailscale,
	})
}

impl From<&Hop> for pb::Hop {
	fn from(hop: &Hop) -> Self {
		Self {
			principal: hop.principal.clone(),
			method:    pb::Method::from(hop.method) as i32,
			from:      hop.from.clone(),
			host:      hop.host.clone(),
			user:      hop.user.clone(),
		}
	}
}

impl TryFrom<pb::Hop> for Hop {
	type Error = DecodeError;

	fn try_from(hop: pb::Hop) -> Result<Self, DecodeError> {
		Ok(Self {
			principal: hop.principal,
			method:    method_of(hop.method)?,
			from:      hop.from,
			host:      hop.host,
			user:      hop.user,
		})
	}
}

impl From<&Identity> for pb::Identity {
	fn from(identity: &Identity) -> Self {
		Self { hops: identity.hops.iter().map(pb::Hop::from).collect() }
	}
}

impl TryFrom<pb::Identity> for Identity {
	type Error = DecodeError;

	/// A chain of 0 or more than [`MAX_HOPS`] hops is malformed.
	fn try_from(identity: pb::Identity) -> Result<Self, DecodeError> {
		if identity.hops.is_empty() || identity.hops.len() > MAX_HOPS {
			return Err(DecodeError::Malformed);
		}
		let hops = identity
			.hops
			.into_iter()
			.map(Hop::try_from)
			.collect::<Result<_, _>>()?;
		Ok(Self { hops })
	}
}

/// `color` as `0xRRGGBB`.
pub(super) const fn pack(color: Rgb8) -> u32 {
	let [r, g, b] = color.0;
	u32::from_be_bytes([0, r, g, b])
}

/// The color `0xRRGGBB` packs (its top byte ignored).
pub(super) const fn unpack(packed: u32) -> Rgb8 {
	let [_, r, g, b] = packed.to_be_bytes();
	Rgb8([r, g, b])
}

impl From<&Theme> for pb::Theme {
	fn from(theme: &Theme) -> Self {
		Self {
			palette:              theme.palette.iter().flat_map(|c| c.0).collect(),
			foreground:           pack(theme.foreground),
			background:           pack(theme.background),
			cursor:               theme.cursor.map(pack),
			cursor_text:          theme.cursor_text.map(pack),
			selection_foreground: theme.selection_foreground.map(pack),
			selection_background: theme.selection_background.map(pack),
		}
	}
}

impl TryFrom<pb::Theme> for Theme {
	type Error = DecodeError;

	/// The carried colors over the default theme's other settings; a
	/// palette that is not 768 bytes is malformed.
	fn try_from(pb: pb::Theme) -> Result<Self, DecodeError> {
		let mut theme = Self::default();
		let (entries, rest) = pb.palette.as_chunks::<3>();
		if entries.len() != theme.palette.len() || !rest.is_empty() {
			return Err(DecodeError::Malformed);
		}
		for (slot, &rgb) in theme.palette.iter_mut().zip(entries) {
			*slot = Rgb8(rgb);
		}
		theme.foreground = unpack(pb.foreground);
		theme.background = unpack(pb.background);
		theme.cursor = pb.cursor.map(unpack);
		theme.cursor_text = pb.cursor_text.map(unpack);
		theme.selection_foreground = pb.selection_foreground.map(unpack);
		theme.selection_background = pb.selection_background.map(unpack);
		Ok(theme)
	}
}

impl From<SurfaceEnv> for pb::SurfaceEnv {
	fn from(env: SurfaceEnv) -> Self {
		let SurfaceEnv {
			enabled,
			dark,
			reduce_motion,
			hour12,
			lenses,
			complete,
			fold_lines,
			no_tray,
			keep_commands,
		} = env;
		Self {
			enabled,
			dark,
			reduce_motion,
			lenses,
			complete,
			hour12,
			// Older daemons read only this.
			whole_output: fold_lines.is_none(),
			fold_lines: fold_lines.map_or_default(NonZeroU32::get),
			no_tray,
			keep_commands,
		}
	}
}

impl From<pb::SurfaceEnv> for SurfaceEnv {
	fn from(pb: pb::SurfaceEnv) -> Self {
		let pb::SurfaceEnv {
			enabled,
			dark,
			reduce_motion,
			lenses,
			complete,
			hour12,
			whole_output,
			fold_lines,
			no_tray,
			keep_commands,
		} = pb;
		let fold_lines = if whole_output {
			None
		} else {
			// An older window sends no length: the default one.
			NonZeroU32::new(fold_lines).or(NonZeroU32::new(profile::FOLD_OUTPUT_LINES))
		};
		Self {
			enabled,
			dark,
			reduce_motion,
			hour12,
			lenses,
			complete,
			fold_lines,
			no_tray,
			keep_commands,
		}
	}
}

impl From<&PluginLaunch> for pb::PluginLaunch {
	fn from(launch: &PluginLaunch) -> Self {
		Self { kind: launch.kind.clone(), args: launch.args.clone(), state: launch.state.clone() }
	}
}

impl From<pb::PluginLaunch> for PluginLaunch {
	fn from(pb: pb::PluginLaunch) -> Self {
		let pb::PluginLaunch { kind, args, state } = pb;
		Self { kind, args, state }
	}
}

impl From<&TabLimits> for pb::TabLimits {
	fn from(limits: &TabLimits) -> Self {
		let Limits { cpus, memory_mib } = limits.limits;
		Self {
			tab:        limits.tab,
			cpus:       cpus.map_or_default(|n| u32::from(n.get())),
			memory_mib: memory_mib.map_or_default(NonZeroU32::get),
		}
	}
}

/// Ceilings `pb` asks for; `None` when it asks for none.
///
/// # Errors
/// [`DecodeError::Malformed`] when its CPU count is past `u16`.
pub(super) fn limits_of(pb: Option<pb::TabLimits>) -> Result<Option<TabLimits>, DecodeError> {
	let Some(pb) = pb else {
		return Ok(None);
	};
	let limits = Limits {
		cpus:       NonZeroU16::new(u16_of(pb.cpus)?),
		memory_mib: NonZeroU32::new(pb.memory_mib),
	};
	Ok((!limits.is_none()).then_some(TabLimits { tab: pb.tab, limits }))
}

impl From<&Spawn> for pb::Spawn {
	fn from(spawn: &Spawn) -> Self {
		Self {
			pane:      spawn.pane,
			cwd:       spawn.cwd.clone(),
			program:   spawn.program.clone(),
			args:      spawn.args.clone(),
			cols:      u32::from(spawn.cols),
			rows:      u32::from(spawn.rows),
			theme:     spawn.theme.as_deref().map(pb::Theme::from),
			keep_open: spawn.keep_open,
			prompt:    spawn.prompt.map(prompt_code),
			plugin:    spawn.plugin.as_ref().map(pb::PluginLaunch::from),
			limits:    spawn.limits.as_ref().map(pb::TabLimits::from),
			reopens:   spawn.reopens,
			folder_of: spawn.folder_of,
		}
	}
}

impl TryFrom<pb::Spawn> for Spawn {
	type Error = DecodeError;

	fn try_from(pb: pb::Spawn) -> Result<Self, DecodeError> {
		Ok(Self {
			pane:      pb.pane,
			cwd:       pb.cwd,
			program:   pb.program,
			args:      pb.args,
			cols:      u16_of(pb.cols)?,
			rows:      u16_of(pb.rows)?,
			theme:     pb
				.theme
				.map(|theme| Theme::try_from(theme).map(Box::new))
				.transpose()?,
			keep_open: pb.keep_open,
			prompt:    pb.prompt.as_deref().map(prompt_of),
			plugin:    pb.plugin.map(PluginLaunch::from),
			limits:    limits_of(pb.limits)?,
			reopens:   pb.reopens,
			folder_of: pb.folder_of,
		})
	}
}

impl From<&ClientInfo> for pb::ClientInfo {
	fn from(client: &ClientInfo) -> Self {
		Self {
			conn:     client.conn,
			identity: Some(pb::Identity::from(&client.identity)),
			kind:     client_kind_code(client.kind),
			since:    client.since,
			window:   client.window.clone(),
			controls: client.controls,
		}
	}
}

impl TryFrom<pb::ClientInfo> for ClientInfo {
	type Error = DecodeError;

	fn try_from(pb: pb::ClientInfo) -> Result<Self, DecodeError> {
		Ok(Self {
			conn:     pb.conn,
			identity: identity_of(pb.identity)?,
			kind:     client_kind_of(pb.kind)?,
			since:    pb.since,
			window:   pb.window,
			controls: pb.controls,
		})
	}
}

/// `state` on the wire.
pub(super) const fn attention_code(state: AttentionState) -> i32 {
	(match state {
		AttentionState::Idle => pb::AttentionState::Idle,
		AttentionState::Working => pb::AttentionState::Working,
		AttentionState::Waiting => pb::AttentionState::Waiting,
		AttentionState::Finished => pb::AttentionState::Finished,
		AttentionState::Failed => pb::AttentionState::Failed,
	}) as i32
}

/// The attention state of wire value `v`.
pub(super) fn attention_of(v: i32) -> Result<AttentionState, DecodeError> {
	Ok(match enum_of(v, pb::AttentionState::Unspecified)? {
		pb::AttentionState::Unspecified | pb::AttentionState::Idle => AttentionState::Idle,
		pb::AttentionState::Working => AttentionState::Working,
		pb::AttentionState::Waiting => AttentionState::Waiting,
		pb::AttentionState::Finished => AttentionState::Finished,
		pb::AttentionState::Failed => AttentionState::Failed,
	})
}

impl From<&Approval> for pb::Approval {
	fn from(approval: &Approval) -> Self {
		Self {
			surface: approval.surface.clone(),
			node:    approval.node.clone(),
			scopes:  approval.scopes,
		}
	}
}

impl From<pb::Approval> for Approval {
	fn from(pb: pb::Approval) -> Self {
		Self { surface: pb.surface, node: pb.node, scopes: pb.scopes }
	}
}

impl From<&PaneSummary> for pb::PaneSummary {
	fn from(pane: &PaneSummary) -> Self {
		Self {
			pane:     pane.pane,
			window:   pane.window.clone(),
			label:    pane.label.clone(),
			program:  pane.program.clone(),
			cwd:      pane.cwd.clone(),
			state:    attention_code(pane.state),
			message:  pane.message.clone(),
			state_ms: pane.state_ms,
			approval: pane.approval.as_ref().map(pb::Approval::from),
			shown:    pane.shown,
		}
	}
}

impl TryFrom<pb::PaneSummary> for PaneSummary {
	type Error = DecodeError;

	fn try_from(pb: pb::PaneSummary) -> Result<Self, DecodeError> {
		Ok(Self {
			pane:     pb.pane,
			window:   pb.window,
			label:    pb.label,
			program:  pb.program,
			cwd:      pb.cwd,
			state:    attention_of(pb.state)?,
			message:  pb.message,
			state_ms: pb.state_ms,
			approval: pb.approval.map(Approval::from),
			shown:    pb.shown,
		})
	}
}

impl From<&ClientSummary> for pb::ClientSummary {
	fn from(client: &ClientSummary) -> Self {
		Self {
			conn:    client.conn,
			kind:    client_kind_code(client.kind),
			window:  client.window.clone(),
			focused: client.focused,
			label:   client.label.clone(),
		}
	}
}

impl TryFrom<pb::ClientSummary> for ClientSummary {
	type Error = DecodeError;

	fn try_from(pb: pb::ClientSummary) -> Result<Self, DecodeError> {
		Ok(Self {
			conn:    pb.conn,
			kind:    client_kind_of(pb.kind)?,
			window:  pb.window,
			focused: pb.focused,
			label:   pb.label,
		})
	}
}

impl From<&Summary> for reply::Attention {
	fn from(summary: &Summary) -> Self {
		Self {
			panes:    summary.panes.iter().map(pb::PaneSummary::from).collect(),
			running:  summary.running,
			working:  summary.working,
			waiting:  summary.waiting,
			attached: summary.attached.clone(),
			kept:     summary.kept.clone(),
			clients:  summary
				.clients
				.iter()
				.map(pb::ClientSummary::from)
				.collect(),
			outdated: summary.outdated,
		}
	}
}

impl TryFrom<reply::Attention> for Summary {
	type Error = DecodeError;

	fn try_from(pb: reply::Attention) -> Result<Self, DecodeError> {
		Ok(Self {
			panes:    pb
				.panes
				.into_iter()
				.map(PaneSummary::try_from)
				.collect::<Result<_, _>>()?,
			running:  pb.running,
			working:  pb.working,
			waiting:  pb.waiting,
			attached: pb.attached,
			kept:     pb.kept,
			clients:  pb
				.clients
				.into_iter()
				.map(ClientSummary::try_from)
				.collect::<Result<_, _>>()?,
			outdated: pb.outdated,
		})
	}
}

impl From<&PushGrant> for pb::PushGrant {
	fn from(grant: &PushGrant) -> Self {
		Self {
			gateway:  grant.gateway.clone(),
			grant:    grant.grant.clone(),
			secret:   grant.secret.clone(),
			key:      Bytes::copy_from_slice(&grant.key),
			device:   grant.device.clone(),
			needs:    grant.needs,
			turns:    grant.turns,
			activity: grant.activity,
		}
	}
}

impl TryFrom<pb::PushGrant> for PushGrant {
	type Error = DecodeError;

	fn try_from(pb: pb::PushGrant) -> Result<Self, DecodeError> {
		Ok(Self {
			gateway:  pb.gateway,
			grant:    pb.grant,
			secret:   pb.secret,
			key:      <[u8; 32]>::try_from(&pb.key[..]).map_err(|_| DecodeError::Malformed)?,
			device:   pb.device,
			needs:    pb.needs,
			turns:    pb.turns,
			activity: pb.activity,
		})
	}
}

impl From<&PaneInfo> for pb::PaneInfo {
	fn from(pane: &PaneInfo) -> Self {
		Self {
			pane:             pane.pane,
			program:          pane.program.clone(),
			args:             pane.args.clone(),
			cwd:              pane.cwd.clone(),
			cols:             u32::from(pane.cols),
			rows:             u32::from(pane.rows),
			width:            u32::from(pane.width),
			height:           u32::from(pane.height),
			exited:           pane.exited,
			identity:         Some(pb::Identity::from(&pane.identity)),
			keep_open:        pane.keep_open,
			title:            pane.title.clone(),
			followed:         pane.followed,
			omp_session_file: pane.omp_session_file.clone(),
			acp_session:      pane.acp_session.clone(),
			quiet_ms:         pane.quiet_ms,
			working:          pane.working,
			hibernated:       pane.hibernated,
			keep_awake:       pane.keep_awake,
			can_sleep:        pane.can_sleep,
			settled:          pane.settled,
		}
	}
}

impl TryFrom<pb::PaneInfo> for PaneInfo {
	type Error = DecodeError;

	fn try_from(pb: pb::PaneInfo) -> Result<Self, DecodeError> {
		Ok(Self {
			pane:             pb.pane,
			program:          pb.program,
			args:             pb.args,
			cwd:              pb.cwd,
			cols:             u16_of(pb.cols)?,
			rows:             u16_of(pb.rows)?,
			width:            u16_of(pb.width)?,
			height:           u16_of(pb.height)?,
			exited:           pb.exited,
			identity:         identity_of(pb.identity)?,
			keep_open:        pb.keep_open,
			title:            pb.title,
			followed:         pb.followed,
			omp_session_file: pb.omp_session_file,
			acp_session:      pb.acp_session,
			quiet_ms:         pb.quiet_ms,
			working:          pb.working,
			hibernated:       pb.hibernated,
			keep_awake:       pb.keep_awake,
			can_sleep:        pb.can_sleep,
			settled:          pb.settled,
		})
	}
}

impl From<&Proc> for pb::Proc {
	fn from(proc: &Proc) -> Self {
		Self {
			pid:  proc.pid,
			name: proc.name.clone(),
			argv: proc.argv.clone(),
			cwd:  proc.cwd.clone(),
		}
	}
}

impl From<pb::Proc> for Proc {
	fn from(pb: pb::Proc) -> Self {
		Self { pid: pb.pid, name: pb.name, argv: pb.argv, cwd: pb.cwd }
	}
}

impl From<(u64, &ProcessInfo)> for reply::Process {
	fn from((id, process): (u64, &ProcessInfo)) -> Self {
		Self {
			id,
			pane: process.pane,
			child: process.child.as_ref().map(pb::Proc::from),
			group: process.group,
			foreground: process.foreground.as_ref().map(pb::Proc::from),
		}
	}
}

impl From<reply::Process> for (u64, ProcessInfo) {
	fn from(pb: reply::Process) -> Self {
		(pb.id, ProcessInfo {
			pane:       pb.pane,
			child:      pb.child.map(Proc::from),
			group:      pb.group,
			foreground: pb.foreground.map(Proc::from),
		})
	}
}

impl From<(u64, &Inspect)> for reply::Inspect {
	fn from((id, inspect): (u64, &Inspect)) -> Self {
		Self {
			id,
			layout: inspect.layout.clone(),
			panes: inspect.panes.iter().map(pb::PaneInfo::from).collect(),
			clients: inspect.clients.iter().map(pb::ClientInfo::from).collect(),
			revision: inspect.revision,
		}
	}
}

impl TryFrom<reply::Inspect> for (u64, Inspect) {
	type Error = DecodeError;

	fn try_from(pb: reply::Inspect) -> Result<Self, DecodeError> {
		Ok((pb.id, Inspect {
			layout:   pb.layout,
			panes:    pb
				.panes
				.into_iter()
				.map(PaneInfo::try_from)
				.collect::<Result<_, _>>()?,
			clients:  pb
				.clients
				.into_iter()
				.map(ClientInfo::try_from)
				.collect::<Result<_, _>>()?,
			revision: pb.revision,
		}))
	}
}

impl From<&Entry> for reply::Entry {
	fn from(entry: &Entry) -> Self {
		Self { rel: entry.rel.clone(), dir: entry.dir }
	}
}

impl From<reply::Entry> for Entry {
	fn from(pb: reply::Entry) -> Self {
		Self { rel: pb.rel, dir: pb.dir }
	}
}

impl From<&Event> for pb::Event {
	fn from(event: &Event) -> Self {
		use event::Kind;
		let kind = match event {
			Event::ClientConnected(client) => Kind::ClientConnected(event::ClientConnected {
				client: Some(pb::ClientInfo::from(client)),
			}),
			Event::ClientLeft(client) => {
				Kind::ClientLeft(event::ClientLeft { client: Some(pb::ClientInfo::from(client)) })
			},
			&Event::PaneSpawned { pane, by } => Kind::PaneSpawned(event::PaneSpawned { pane, by }),
			&Event::PaneResized { pane, cols, rows } => Kind::PaneResized(event::PaneResized {
				pane,
				cols: u32::from(cols),
				rows: u32::from(rows),
			}),
			&Event::PaneClosed { pane, by } => Kind::PaneClosed(event::PaneClosed { pane, by }),
			&Event::PaneExited { pane, status } => {
				Kind::PaneExited(event::PaneExited { pane, status })
			},
			&Event::LayoutChanged { by } => Kind::LayoutChanged(event::LayoutChanged { by }),
			Event::TitleChanged { pane, title } => {
				Kind::TitleChanged(event::TitleChanged { pane: *pane, title: title.clone() })
			},
			Event::CwdChanged { pane, cwd, followed } => Kind::CwdChanged(event::CwdChanged {
				pane:     *pane,
				cwd:      cwd.clone(),
				followed: *followed,
			}),
			&Event::Bell { pane } => Kind::Bell(event::Bell { pane }),
			&Event::PaneHibernated { pane } => Kind::PaneHibernated(event::PaneHibernated { pane }),
			&Event::PaneWoke { pane } => Kind::PaneWoke(event::PaneWoke { pane }),
			&Event::StatusChanged { pane, state } => {
				Kind::StatusChanged(event::StatusChanged { pane, state: attention_code(state) })
			},
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Event> for Event {
	type Error = DecodeError;

	fn try_from(pb: pb::Event) -> Result<Self, DecodeError> {
		use event::Kind;
		let client =
			|client: Option<pb::ClientInfo>| client.ok_or(DecodeError::Malformed)?.try_into();
		Ok(match pb.kind.ok_or(DecodeError::Unknown)? {
			Kind::ClientConnected(e) => Self::ClientConnected(client(e.client)?),
			Kind::ClientLeft(e) => Self::ClientLeft(client(e.client)?),
			Kind::PaneSpawned(e) => Self::PaneSpawned { pane: e.pane, by: e.by },
			Kind::PaneResized(e) => {
				Self::PaneResized { pane: e.pane, cols: u16_of(e.cols)?, rows: u16_of(e.rows)? }
			},
			Kind::PaneClosed(e) => Self::PaneClosed { pane: e.pane, by: e.by },
			Kind::PaneExited(e) => Self::PaneExited { pane: e.pane, status: e.status },
			Kind::LayoutChanged(e) => Self::LayoutChanged { by: e.by },
			Kind::TitleChanged(e) => Self::TitleChanged { pane: e.pane, title: e.title },
			Kind::CwdChanged(e) => {
				Self::CwdChanged { pane: e.pane, cwd: e.cwd, followed: e.followed }
			},
			Kind::Bell(e) => Self::Bell { pane: e.pane },
			Kind::PaneHibernated(e) => Self::PaneHibernated { pane: e.pane },
			Kind::PaneWoke(e) => Self::PaneWoke { pane: e.pane },
			Kind::StatusChanged(e) => {
				Self::StatusChanged { pane: e.pane, state: attention_of(e.state)? }
			},
		})
	}
}
