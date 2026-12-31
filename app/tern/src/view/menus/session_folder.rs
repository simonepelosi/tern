//! Shared Session Start folder editing for the desktop and phone.

use stencil_i18n::tr;
use stencil_ui::{EventKind, Key, NodeId};

use super::Tern;
use crate::{
	browse::Source,
	session::{
		Session,
		hosts::{HostId, HostState, host_of, on_this_machine},
	},
	view::{
		self,
		git::pathpick::{self, Picker},
		services::Capability,
	},
};

pub(in crate::view) enum Error {
	Gone,
	Disconnected,
	Unsupported,
}

/// Gets the draft and its filesystem before opening the editor.
pub(in crate::view) fn draft(app: &Tern, id: u64) -> Result<(String, String, Source), Error> {
	let space = app.session.space_of(id).ok_or(Error::Gone)?;
	let host = host_of(id);
	let source = if on_this_machine(host) {
		Source::Local
	} else {
		let client = connected_client(&app.session, host).ok_or(Error::Disconnected)?;
		if !app.session.supports_space_start_folder(host) {
			return Err(Error::Unsupported);
		}
		Source::Remote(client.clone())
	};
	Ok((space.name.clone(), space.start_folder.clone().unwrap_or_default(), source))
}

fn connected_client(session: &Session, host: HostId) -> Option<&crate::daemon::client::Client> {
	session
		.host(host)
		.filter(|h| h.link.state == HostState::Connected)?
		.link
		.client()
}

pub(in crate::view) struct Editor {
	id:                u64,
	pub(super) picker: Picker,
	phone:             bool,
}

impl Editor {
	/// Both surfaces own the same draft. Only dismissal differs.
	pub(in crate::view) fn bind(
		app: &mut Tern,
		id: u64,
		owner: NodeId,
		picker: Picker,
		phone: bool,
	) {
		let input = picker.input;
		app.ui.set_state(owner, Self { id, picker, phone });
		if !on_this_machine(host_of(id)) {
			app.subscribe_tracked(owner, &[Capability::Browse, Capability::Session], move |app| {
				view::defer_tracked(&mut app.ui, move |app| Self::sync_browse(app, owner));
			});
		}
		// Let the picker handle Enter on a highlighted completion first.
		app.ui.on_event(owner, EventKind::KeyDown, move |doc, ev| {
			if ev.target == input
				&& ev.key == Some(Key::Enter)
				&& !(ev.mods.primary || ev.mods.secondary || ev.mods.alt || ev.is_prevented())
			{
				ev.prevent();
				ev.stop();
				view::defer(doc, move |app| Self::save(app, owner));
			}
		});
	}

	pub(in crate::view) fn sync_browse(app: &mut Tern, owner: NodeId) {
		let Some(editor) = app.ui.state::<Self>(owner) else {
			return;
		};
		let host = host_of(editor.id);
		if !on_this_machine(host) {
			let picker = editor.picker;
			pathpick::poll_remote(&mut app.ui, picker, connected_client(&app.session, host));
		}
	}

	pub(in crate::view) fn save(app: &mut Tern, owner: NodeId) {
		let Some(editor) = app.ui.state::<Self>(owner) else {
			return;
		};
		let value = app.ui.input_value(editor.picker.input);
		let (id, phone) = (editor.id, editor.phone);
		app.session.set_session_start_folder(id, value);
		if phone {
			view::phone_sheet::close(app);
		} else {
			super::cancel_editor(app, owner);
		}
	}
}

impl Error {
	pub(in crate::view) fn show(self, app: &mut Tern) {
		let message = match self {
			Self::Gone => return,
			Self::Disconnected => tr!("cli.session_hosts.the_host_is_not_connected"),
			Self::Unsupported => tr!("core.menus.session_start_folder_unsupported"),
		};
		stencil_kit::toast_level(&mut app.ui, stencil_kit::ToastLevel::Error, &message, "");
	}
}
