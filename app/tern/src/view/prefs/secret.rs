//! A secret's row: a password field that only writes to the secret store
//! ([`stencil_secrets`]), never `settings.json`. The row shows whether one is
//! saved, never the secret itself, and offers to clear it. A secret is tied
//! to the address it goes to ([`bound`]): there is no row before there is an
//! address, and a changed address asks for the secret again.

use std::borrow::Cow;

use stencil_i18n::tr;
use stencil_kit::prefs as kit;
use stencil_ui::{Document, Event, Key, NodeId, Tag, ui};

use super::TernPrefsModel;
use crate::{
	background_profile::digest,
	settings::{Settings, secret as bound},
	view::{Tern, defer, keymap::chord_label},
};

/// A secret the pages edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Secret {
	/// The self-hosted E2B API's key (Hosts › Cloud).
	#[cfg(cloud)]
	ApiKey,
	/// The profile digest's bearer token (Advanced).
	DigestToken,
}

/// How many [`Secret`]s there are.
const COUNT: usize = Secret::ALL.len();

impl Secret {
	/// Every secret, in declaration order.
	const ALL: &'static [Self] = &[
		#[cfg(cloud)]
		Self::ApiKey,
		Self::DigestToken,
	];

	/// Its account in the secret store.
	const fn account(self) -> &'static str {
		match self {
			#[cfg(cloud)]
			Self::ApiKey => crate::settings::cloud::API_KEY_ACCOUNT,
			Self::DigestToken => digest::TOKEN_ACCOUNT,
		}
	}

	/// The row's label.
	fn label(self) -> Cow<'static, str> {
		match self {
			#[cfg(cloud)]
			Self::ApiKey => tr!("prefs.hosts.api_key"),
			Self::DigestToken => tr!("prefs.pages.digest_token"),
		}
	}

	/// The empty field's placeholder while none is saved.
	fn paste(self) -> String {
		match self {
			#[cfg(cloud)]
			Self::ApiKey => tr!("prefs.hosts.paste_key_then", shortcut = chord_label("enter")),
			Self::DigestToken => {
				tr!("prefs.pages.paste_token_then", shortcut = chord_label("enter"))
			},
		}
	}

	/// The Clear button's title.
	fn clear(self) -> Cow<'static, str> {
		match self {
			#[cfg(cloud)]
			Self::ApiKey => tr!("prefs.hosts.clear_the_saved_api_key"),
			Self::DigestToken => tr!("prefs.pages.clear_the_saved_token"),
		}
	}

	/// The address it goes to under `settings`, `None` when they name none.
	fn address(self, settings: &Settings) -> Option<String> {
		match self {
			#[cfg(cloud)]
			Self::ApiKey => settings.cloud.self_hosted.api(),
			Self::DigestToken => digest::endpoint(&settings.profile_digest_url).map(String::from),
		}
	}
}

/// What the store holds of a secret.
#[derive(Clone)]
enum Held {
	/// None is saved, or one tied to no address, which is of no use.
	Nothing,
	/// One is, for this address.
	For(String),
}

impl Held {
	/// What `saved`, as the store has it, holds.
	fn of(saved: Option<&[u8]>) -> Self {
		saved
			.and_then(bound::unbind)
			.map_or(Self::Nothing, |(to, _)| Self::For(to.to_owned()))
	}
}

/// What a row shows of its secret.
#[derive(Clone, Default)]
pub struct Status {
	/// What is saved; `None` until the first read lands.
	held: Option<Held>,
	/// Whether a read, store or clear is running.
	busy: bool,
}

/// Every secret's [`Status`], by `Secret as usize`.
pub type Statuses = [Status; COUNT];

/// A secret's state between frames.
#[derive(Default)]
struct Slot {
	/// What is saved; `None` until the first read lands.
	held:    Option<Held>,
	/// The running read, store or clear: what is saved after it.
	running: Option<flume::Receiver<Result<Held, String>>>,
}

/// What the pages know of the secrets they edit.
#[derive(Default)]
pub struct Secrets([Slot; COUNT]);

impl Secrets {
	/// The model snapshot.
	pub(super) fn statuses(&self) -> Statuses {
		self
			.0
			.each_ref()
			.map(|slot| Status { held: slot.held.clone(), busy: slot.running.is_some() })
	}
}

/// What to do with a secret in the store.
enum Op {
	/// See whether one is saved.
	Read,
	/// Save this one, as [`bound::bind`] spells it.
	Store(String),
	/// Delete it.
	Clear,
}

/// Appends `secret`'s row to section `sec`, once the settings name the
/// address it goes to. Whether one is saved is read once, off the UI thread:
/// the keychain may block.
pub(super) fn row(
	doc: &mut Document,
	prefs: kit::Prefs,
	model: &TernPrefsModel,
	sec: NodeId,
	secret: Secret,
) {
	let Some(address) = secret.address(&model.settings) else {
		return;
	};
	let Status { held, busy } = &model.secrets[secret as usize];
	let busy = *busy;
	let saved = held
		.as_ref()
		.map(|held| matches!(held, Held::For(to) if *to == address));
	if saved.is_none() && !busy {
		defer(doc, move |app| run(app, secret, Op::Read));
	}
	let hint = match saved {
		Some(true) => tr!("prefs.hosts.saved_in_your_keychain_type_a_new"),
		Some(false) => tr!("prefs.hosts.saved_in_your_keychain_never_in_settings"),
		None => tr!("prefs.hosts.reading_your_keychain"),
	};
	let label = secret.label();
	let ctl = kit::row(doc, prefs, sec, &label, &hint);
	let placeholder = if saved == Some(true) {
		tr!("prefs.hosts.saved_type_to_replace").into_owned()
	} else {
		secret.paste()
	};
	let title = format!("{label}  {}", chord_label("enter"));
	let input = doc.create(Tag::Input);
	doc.append(ctl, input);
	ui!(patch doc, input =>
		<input class="pf-in" type="password" placeholder={placeholder} autocomplete="off"
			spellcheck="false" aria-label={label.into_owned()} title={title}
			on:keydown={move |doc: &mut Document, ev: &mut Event| {
				if ev.key != Some(Key::Enter) {
					return;
				}
				ev.prevent();
				let typed = doc.input_value(ev.current).trim().to_owned();
				if typed.is_empty() {
					return;
				}
				let stored = super::with_model(doc, prefs, |m| {
					if m.secrets[secret as usize].busy {
						return None;
					}
					secret
						.address(&m.settings)
						.map(|to| bound::bind(&to, &typed))
				});
				let Some(stored) = stored else {
					return;
				};
				doc.set_input_value(ev.current, "");
				defer(doc, move |app| run(app, secret, Op::Store(stored)));
			}}/>
	);
	if saved == Some(true) && !busy {
		let btn = doc.create(Tag::Button);
		doc.append(ctl, btn);
		let clear = secret.clear();
		ui!(patch doc, btn =>
			<button class="btn sm" title={clear.clone()} aria-label={clear}
				on:click={move |doc: &mut Document, _| defer(doc, move |app| run(app, secret, Op::Clear))}>{tr!("prefs.hosts.clear")}</button>
		);
	}
}

/// Runs `op` against the secret store on a thread (calls may block on the
/// keychain); [`poll`] applies the outcome. One at a time per secret.
fn run(app: &mut Tern, secret: Secret, op: Op) {
	if app.prefs.secrets.0[secret as usize].running.is_some() {
		return;
	}
	let (tx, rx) = flume::bounded(1);
	let wake = app.service_wake(crate::view::services::Capability::Prefs);
	let secrets = stencil_secrets::secrets();
	let account = secret.account();
	let spawned =
		stencil_thread::Builder::new("tern-secret", stencil_thread::Qos::User).spawn(move || {
			let result = match op {
				Op::Read => secrets.get(account).map(|s| Held::of(s.as_deref())),
				Op::Store(stored) => secrets
					.set(account, stored.as_bytes())
					.map(|()| Held::of(Some(stored.as_bytes()))),
				Op::Clear => secrets.delete(account).map(|_| Held::Nothing),
			};
			let _ = tx.send(result.map_err(|e| e.to_string()));
			wake.wake();
		});
	if let Err(error) = spawned {
		tracing::warn!(%error, account, "cannot start the secret worker");
		return;
	}
	app.prefs.secrets.0[secret as usize].running = Some(rx);
}

/// Applies finished reads, stores and clears: the row shows the new state; a
/// failure says so in a toast.
pub(super) fn poll(app: &mut Tern) {
	for &secret in Secret::ALL {
		let slot = &mut app.prefs.secrets.0[secret as usize];
		let Some(rx) = &slot.running else {
			continue;
		};
		let result = match rx.try_recv() {
			Ok(result) => result,
			Err(flume::TryRecvError::Empty) => continue,
			Err(_) => Err(tr!("prefs.hosts.the_keychain_call_stopped").into_owned()),
		};
		slot.running = None;
		match result {
			Ok(held) => slot.held = Some(held),
			Err(error) => {
				tracing::warn!(%error, account = secret.account(), "secret store");
				// Unknown after a failed read; unchanged after a failed write.
				slot.held.get_or_insert(Held::Nothing);
				stencil_kit::toast_level(
					&mut app.ui,
					stencil_kit::ToastLevel::Error,
					&tr!("prefs.hosts.cannot_reach_your_keychain"),
					&error,
				);
			},
		}
		super::refresh(app);
		app.render();
	}
}
