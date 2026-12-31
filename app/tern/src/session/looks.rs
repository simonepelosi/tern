//! How every screen looks and behaves ([`Looks`]): the window's settings,
//! applied to the screens here and told to every host's daemon.

use super::*;

impl Session {
	/// The daemon client of every connected host, in host order: where a
	/// changed look goes.
	pub(super) fn clients(&self) -> impl Iterator<Item = &crate::daemon::client::Client> {
		self.hosts.iter().filter_map(|h| h.link.client.as_ref())
	}

	/// Tells `client` the whole look (colors, surfaces, scrollback, lenses,
	/// native prompts, the prompt config and any preview), so a host's
	/// daemon draws its panes as this window does from the moment it joins.
	pub(crate) fn tell_looks(&self, client: &crate::daemon::client::Client) {
		client.theme(self.looks.theme);
		client.surfaces(self.looks.surfaces);
		client.scrollback(self.looks.scrollback);
		client.lenses(self.settings.lenses_disabled.clone());
		client.native_prompt(self.looks.native_prompt);
		client.viewer_settings(crate::settings::viewer_projection(&self.settings).to_string());
		client.prompt_config(self.looks.prompt.clone());
		if self.looks.preview.is_some() {
			client.prompt_preview(self.looks.preview.clone());
		}
	}

	/// What the surface `hello` tells programs.
	pub const fn surface_env(&self) -> stencil_term::SurfaceEnv {
		self.looks.surfaces
	}

	/// Follows the window's appearance and Reduce Motion for program
	/// surfaces, with the surface settings: every screen (and the daemons')
	/// answers `hello` with them, and programs with an open surface get
	/// `theme`/`motion` events when they flip, and a `features` event when
	/// the agents tray is turned on or off.
	pub fn set_surface_view(&mut self, dark: bool, reduce_motion: bool) {
		self.set_surface_look(dark, reduce_motion, self.looks.surfaces.hour12);
	}

	/// Updates the time convention offered to surface programs when the browser
	/// changes it.
	#[cfg(wasm)]
	pub(crate) fn set_surface_hour12(&mut self, hour12: bool) {
		let stencil_term::SurfaceEnv { dark, reduce_motion, .. } = self.looks.surfaces;
		self.set_surface_look(dark, reduce_motion, hour12);
	}

	fn set_surface_look(&mut self, dark: bool, reduce_motion: bool, hour12: bool) {
		let env = stencil_term::SurfaceEnv {
			enabled: self.settings.native_surfaces,
			dark,
			reduce_motion,
			hour12,
			lenses: self.settings.command_lenses,
			complete: self.settings.native_completion,
			fold_lines: NonZeroU32::new(self.settings.fold_output_lines),
			no_tray: !self.settings.agents_tray,
			keep_commands: self.settings.command_blocks,
		};
		let was = self.looks.surfaces;
		if env == was {
			return;
		}
		self.looks.surfaces = env;
		for client in self.clients() {
			client.surfaces(env);
		}
		// Daemons from this level tell their programs whether the tray is
		// there themselves: they also hide it from a window too old to draw
		// it, which this window's mirror does not know of.
		let told: Vec<hosts::HostId> = self
			.hosts
			.iter()
			.filter(|h| {
				h.link
					.client
					.as_ref()
					.is_some_and(|c| c.level() >= crate::daemon::wire::FEATURES_LEVEL)
			})
			.map(|h| h.id)
			.collect();
		for (id, term) in self
			.panes
			.iter_mut()
			.filter_map(|p| Some((p.id, p.term.as_mut()?)))
		{
			let tells = !told.contains(&hosts::host_of(id));
			term.respond(|screen| {
				screen.set_surface_env(env);
				// Dropped by the screen unless a program listens.
				if env.dark != was.dark {
					screen.surface_event(&serde_json::json!({"ev": "theme", "dark": env.dark}));
				}
				if env.reduce_motion != was.reduce_motion {
					screen
						.surface_event(&serde_json::json!({"ev": "motion", "reduce": env.reduce_motion}));
				}
				if tells && env.no_tray != was.no_tray {
					let features = screen.surface_features();
					screen.surface_event(&serde_json::json!({"ev": "features", "features": features}));
				}
			});
		}
	}

	/// The terminal colors programs see now ([`Self::set_colors`]).
	pub const fn colors(&self) -> &stencil_term::Theme {
		&self.looks.theme
	}

	/// Switches every program (and those started later) to `colors`, the
	/// applied theme variant's ([`profile::theme`]); programs that asked
	/// get a color-scheme report when it flips between light and dark.
	pub fn set_colors(&mut self, colors: stencil_term::Theme) {
		if self.looks.theme == colors {
			return;
		}
		self.looks.theme = colors;
		for client in self.clients() {
			client.theme(colors);
		}
		// Also the text that stays of a program that ended or was lost.
		for term in self
			.panes
			.iter_mut()
			.filter_map(|p| p.term.as_mut().or(p.ended.as_mut()))
		{
			term.respond(|screen| screen.set_theme(colors));
		}
	}

	/// Applies a changed [`Settings::scrollback_lines`]: every pane (its
	/// screen here and its daemon's) keeps that many lines from now on, a
	/// lower cap dropping the oldest at once.
	pub(super) fn apply_scrollback(&mut self) {
		let lines = self.settings.scrollback_lines;
		if lines == self.looks.scrollback {
			return;
		}
		self.looks.scrollback = lines;
		for client in self.clients() {
			client.scrollback(lines);
		}
		for term in self.panes.iter_mut().filter_map(|p| p.term.as_mut()) {
			term.screen_mut().set_scrollback_lines(lines);
		}
	}

	/// Applies a changed [`Settings::native_prompt`]: every daemon forks
	/// shells with or without their native prompt from now on.
	pub(super) fn apply_native_prompt(&mut self) {
		let on = self.settings.native_prompt;
		if on == self.looks.native_prompt {
			return;
		}
		self.looks.native_prompt = on;
		for client in self.clients() {
			client.native_prompt(on);
		}
	}

	/// Tells every host's daemon this window's own settings a plugin UI may
	/// read ([`crate::settings::viewer_projection`]): the VMs it runs for
	/// this window read them, not the host's.
	pub(super) fn tell_viewer_settings(&self) {
		let said = crate::settings::viewer_projection(&self.settings).to_string();
		for client in self.clients() {
			client.viewer_settings(said.clone());
		}
	}

	/// Applies a changed [`Settings::lenses_disabled`]: every pane (its
	/// screen here and its daemon's) leaves those built-in lenses off from
	/// its next command on.
	pub(super) fn apply_lenses(&self) {
		if !self.lenses.set_off(&self.settings.lenses_disabled) {
			return;
		}
		for client in self.clients() {
			client.lenses(self.settings.lenses_disabled.clone());
		}
	}
}
