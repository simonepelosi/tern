//! Move to Applications: the question a downloaded bundle asks at launch.
//!
//! A bundle started from a disk image, App Translocation or Downloads
//! ([`crate::firstrun::Relocation`]) asks ([`ask`]) unless "Don't ask
//! again" turned
//! [`Settings::ask_to_move`](crate::settings::Settings::ask_to_move) off.
//!
//! Boot holds the session daemon back while the question is open
//! ([`Session::defer_daemon`]): Move copies the bundle into Applications,
//! starts the copy and quits, so no daemon ever runs from the disk image
//! (it would keep the image busy and run the copy that is going away).
//! Not Now, a failed move or a dismissed dialog attach to the daemon
//! as a launch always does ([`Session::resume_daemon`]).
//!
//! [`Session::defer_daemon`]: crate::session::Session::defer_daemon
//! [`Session::resume_daemon`]: crate::session::Session::resume_daemon

use stencil_i18n::tr;
use stencil_kit::ToastLevel;
use stencil_window::system::{DialogResult, MessageBox, MessageKind};

use super::Tern;
use crate::firstrun::{self, Relocation};

/// Asks whether to move `from` to Applications (boot, the daemon deferred).
pub fn ask(app: &mut Tern, from: Relocation) {
	let question = MessageBox {
		kind:     MessageKind::Question,
		title:    None,
		message:  tr!("stage.relocate.move_tern_to_applications").into_owned(),
		detail:   Some(tr!("stage.relocate.tern_keeps_itself_up_to_date_from").into_owned()),
		buttons:  vec![
			tr!("stage.relocate.move_to_applications").into_owned(),
			tr!("stage.relocate.not_now").into_owned(),
		],
		default:  0,
		cancel:   Some(1),
		checkbox: Some((tr!("stage.ask.don_t_ask_again").into_owned(), false)),
	};
	crate::view::ask::message_box_then(app, question, move |app: &mut Tern, result| {
		answer(app, &from, &result);
	});
}

/// The question [`ask`] asked about `from` answered `result`.
fn answer(app: &mut Tern, from: &Relocation, result: &DialogResult) {
	let (button, checked) = match result {
		DialogResult::Message { button, checked } => (Some(*button), *checked),
		_ => (None, false),
	};
	if checked {
		app.session.settings.ask_to_move = false;
		app.session.save_settings();
	}
	if button == Some(0) {
		let _span = tracing::debug_span!("app_relocate").entered();
		match from.run().and_then(|dest| firstrun::open(&dest)) {
			Ok(()) => {
				tracing::info!("application relocated");
				app.quit = true;
				app.render();
				return;
			},
			Err(message) => {
				tracing::warn!(error = %message, "cannot relocate application");
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					&tr!("stage.relocate.couldn_t_move_tern_to_applications"),
					&message,
				);
			},
		}
	}
	app.session.resume_daemon();
	app.render();
}
