//! World commands for themes, scrolling and copying (see `world`).

use stencil_harness::CommandError;
use stencil_i18n::tr;
use stencil_window::grammar::Grammar;

use super::{Tern, keys, theme_picker};

/// A `QoL` world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Qol {
	/// Keeps the named theme's look for the appearance given; without one,
	/// the look `name` names ([`crate::themes::Themes::look`]: omp's look of
	/// that name, else the theme's look for the window's appearance, else
	/// its other one) for its own appearance.
	///
	/// The name is a theme's id or title, or omp's name of one of its looks
	/// (`dark-nord`); the other appearance keeps its choice.
	#[op("theme [{appearance}] {name}")]
	Theme {
		/// The appearance to keep it for; `None`: as above.
		appearance: Option<Appearance>,
		/// The theme's name.
		name:       String,
	},
	/// Opens the theme picker, arrowed to the named theme when given (its
	/// look for the picker's appearance, else its other one).
	///
	/// The arrowed theme previews live on the window.
	#[op("themes [{name}]")]
	Themes(Option<String>),
	/// Scrolls the focused pane that many lines back (negative: towards the
	/// live end).
	///
	/// It shows the scrollbar. An inline surface (omp's transcript, in every
	/// chat style) scrolls with the pane, by that many rows of pixels, so
	/// `scroll 1000` reaches the top of a long transcript while `scroll -N`
	/// from the live end moves nothing. What scrolls itself (a surface cover
	/// such as `/settings`, an overlay's list) takes the window's `move X Y`
	/// over it, then `wheel DX DY`, instead.
	#[op("scroll {lines}")]
	Scroll(i32),
	/// Copies the focused pane's selection (the copy feedback).
	#[op("copy")]
	Copy,
}

/// The appearance `theme` keeps a theme for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Appearance {
	/// The dark appearance.
	#[op("dark")]
	Dark,
	/// The light appearance.
	#[op("light")]
	Light,
}

impl Qol {
	/// Runs the command.
	pub fn run(&self, app: &mut Tern) -> Result<(), CommandError> {
		match self {
			Self::Theme { appearance, name } => {
				let wanted = app.dark_slot();
				let s = &mut app.session;
				let look = match appearance {
					Some(a) => s.themes.find(name, *a == Appearance::Dark),
					None => s.themes.look(name, wanted),
				};
				let Some(look) = look else {
					return Err(CommandError::Failed(format!("no theme called {name:?}")));
				};
				s.set_theme(look);
				app.render();
			},
			Self::Themes(name) => {
				app.render();
				theme_picker::open(app);
				if let Some(name) = name
					&& !theme_picker::preview_named(app, name)
				{
					return Err(CommandError::Failed(format!("no theme called {name:?}")));
				}
			},
			Self::Scroll(lines) => {
				let Some(id) = app.session.focus_id() else {
					return Err(CommandError::Failed(tr!("stage.qol.no_pane_has_focus").into_owned()));
				};
				let Tern { ui, session, stage, .. } = app;
				if let (Some(term), Some(handle)) = (
					session
						.pane_mut(id)
						.and_then(crate::session::Pane::navigable_mut),
					stage.grid_handle(id),
				) {
					handle.with_grid(ui, |grid, ui| grid.scroll_by(ui, term, *lines));
				}
			},
			Self::Copy => {
				if let Some(id) = app.session.focus_id() {
					keys::copy(app, id);
				}
			},
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::{Appearance, Qol};

	#[test]
	fn theme_names_its_appearance_only_with_two_words() {
		let theme = |line: &str| line.parse::<Qol>();
		// omp has a theme called "dark": one word is always a name.
		assert_eq!(theme("theme dark"), Ok(Qol::Theme { appearance: None, name: "dark".into() }));
		assert_eq!(
			theme("theme light dark-nord"),
			Ok(Qol::Theme { appearance: Some(Appearance::Light), name: "dark-nord".into() })
		);
		assert!(theme("theme dim dark-nord").is_err());
		assert!(theme("theme").is_err());
		for command in [Qol::Theme { appearance: None, name: "dark".into() }, Qol::Theme {
			appearance: Some(Appearance::Dark),
			name:       "light".into(),
		}] {
			assert_eq!(theme(&command.to_string()), Ok(command));
		}
	}
}
