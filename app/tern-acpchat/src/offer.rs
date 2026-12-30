//! The question a typed agent CLI asks once, before Tern's chat first takes
//! it over: an alert over the pane offering the chat or the agent's own
//! interface, drawn like Tern's own alerts (role [`ROLE`]: the agent's icon
//! on an accent tile, the title and copy centered, the chat a full-width
//! button over the plain one). Enter picks the chat, Esc the agent's own
//! interface; Space flips the box under the copy, which lets agents draft
//! feedback to Tern. The alert leaves nothing behind in the pane; saving the
//! answer is the caller's.

use stencil_acp::catalog::{Agent, AgentIcon};
use stencil_i18n::tr;
use tern_sdk::{
	Error, Font, Input, Options, Session, SurfaceOptions, View,
	ui::{self, Icon, html},
};

/// The overlay's role, which Tern draws as one of its alerts
/// (`omp-panels.css`).
const ROLE: &str = "omp.overlay.alert";

/// What [`offer`] got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offer {
	/// Open the agent in Tern's chat.
	Chat {
		/// Agents may draft feedback to Tern.
		feedback: bool,
	},
	/// Run the agent's own interface.
	Own {
		/// Agents may draft feedback to Tern.
		feedback: bool,
	},
	/// Ctrl+C, Ctrl+D or the pane closing: run nothing.
	Dismissed,
	/// The terminal can't show the alert (no TSP here).
	Unsupported,
}

/// What the alert's controls say.
#[derive(Clone, Copy)]
enum Msg {
	/// Open the chat.
	Chat,
	/// Run the agent's own interface.
	Own,
	/// The feedback box flipped to this.
	Feedback(bool),
}

/// Asks in this pane whether `agent` opens in Tern's chat or in its own
/// interface, its feedback box ticked when `feedback` says so already, and
/// takes the alert away once answered.
pub fn offer(agent: &Agent, feedback: bool) -> Offer {
	let mut session = match Session::connect(Options::new()) {
		Ok(Some(session)) => session,
		Ok(None) => return Offer::Unsupported,
		Err(err) => {
			tracing::warn!(%err, "connecting to Tern failed");
			return Offer::Unsupported;
		},
	};
	let answer = ask(&mut session, agent, feedback).unwrap_or_else(|err| {
		if !matches!(err, Error::InputClosed) {
			tracing::warn!(%err, "asking about Tern's chat failed");
		}
		Offer::Dismissed
	});
	if let Err(err) = session.close() {
		tracing::warn!(%err, "closing the TSP session failed");
	}
	answer
}

/// Shows the alert on a surface of `session` and waits for the answer.
fn ask(session: &mut Session<Msg>, agent: &Agent, mut feedback: bool) -> Result<Offer, Error> {
	let surface = SurfaceOptions::flow()
		.keep(false)
		.closable(true)
		.font(Font::Sans);
	let sf = session.open(surface)?;
	session.render(sf, view(agent, feedback))?;
	loop {
		let msg = match session.next(None)? {
			Some(Input::Msg(msg, _)) => Some(msg),
			Some(Input::Key(key)) if key.is("enter") => Some(Msg::Chat),
			Some(Input::Key(key)) if key.is("escape") => Some(Msg::Own),
			Some(Input::Key(key)) if key.is("space") => Some(Msg::Feedback(!feedback)),
			Some(Input::Key(key)) if key.is("ctrl+c") || key.is("ctrl+d") => {
				return Ok(Offer::Dismissed);
			},
			_ => None,
		};
		match msg {
			Some(Msg::Chat) => return Ok(Offer::Chat { feedback }),
			Some(Msg::Own) => return Ok(Offer::Own { feedback }),
			Some(Msg::Feedback(now)) => {
				feedback = now;
				session.render(sf, view(agent, feedback))?;
			},
			None => {},
		}
		if !session.is_open(sf) {
			return Ok(Offer::Dismissed);
		}
	}
}

/// The alert for `agent`, its box ticked when `feedback`.
fn view(agent: &Agent, feedback: bool) -> View<Msg> {
	let name = agent.name.as_str();
	let icon = match agent.icon {
		AgentIcon::Named(icon) => Icon::from(icon),
		AgentIcon::Svg(_) | AgentIcon::None => Icon::Tern,
	};
	let alert = ui::overlay()
		.key("offer")
		.role(ROLE)
		.modal(true)
		.icon(icon)
		.head(tr!("offer.title", name = name))
		.child(ui::text(tr!("offer.body", name = name)).key("body"))
		.child(ui::text(ui::span(tr!("offer.help")).style("muted")).key("help"))
		.child(
			html::label()
				.key("feedback")
				.child(
					html::checkbox("feedback", "on")
						.key("box")
						.checked(feedback)
						.on_change(move |change| Msg::Feedback(change.checked.unwrap_or(!feedback))),
				)
				.child(html::span(tr!("offer.feedback")).key("label")),
		)
		.foot(
			ui::col()
				.key("foot")
				.child(
					ui::button(tr!("offer.open"))
						.key("chat")
						.variant("primary")
						.keys(["enter"])
						.on_click(Msg::Chat),
				)
				.child(
					ui::button(tr!("model.passthrough", name = name))
						.key("own")
						.variant("quiet")
						.keys(["escape"])
						.on_click(Msg::Own),
				),
		);
	View::new().layer([alert])
}
