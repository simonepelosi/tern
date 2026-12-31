//! The window's per-frame pass over its panes and hosts ([`Session::poll`]).

use stencil_filetype::{clipboard::Text, mime};

use super::{exits::Exit, *};

/// What [`Session::poll`] changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polled {
	/// Nothing.
	Nothing,
	/// Only panes' screens: output without events, exits or other state.
	Screens,
	/// The session's state (and maybe screens too).
	State,
}

impl Session {
	/// Whether pane `pane`'s program failed unseen, by its mark or, with a
	/// newer one over it, its inbox entry (a pane from another window brings
	/// its mark without entries).
	pub(crate) fn failed_unseen(&self, pane: u64) -> bool {
		self
			.pane(pane)
			.is_some_and(|p| p.signals.alert == Some(Alert::Failed))
			|| self
				.inbox
				.entries()
				.iter()
				.any(|e| e.pane == pane && e.alert == Alert::Failed)
	}

	/// A worker can be inside one large frame or a disk-backed blob read.
	/// Don't wait for it in the loop over every pane. Starting a parser
	/// releases the initial lease, so take it again before touching the
	/// screen; in later turns this merely observes the lease already held.
	#[cfg(native)]
	pub(super) fn prepare_pump(
		term: &mut Terminal,
		clock: SurfaceClock,
		now: u64,
		wake: Option<&Wake>,
	) -> bool {
		if !term.try_acquire() {
			return false;
		}
		term.set_surface_clock_ms(clock, now);
		if let Some(wake) = wake {
			term.parse_in_background(wake.clone());
			return term.try_acquire();
		}
		true
	}

	/// Parses queued output of every pane, handles what the programs asked
	/// for and notices exits; says what changed.
	pub fn poll(&mut self) -> Polled {
		let _span = tracing::trace_span!("session_poll", panes = self.panes.len()).entered();
		#[cfg(native)]
		let daemon_changed =
			self.poll_attempts() | self.apply_daemon() | self.poll_plugins() | self.poll_prompts();
		#[cfg(wasm)]
		let daemon_changed = self.apply_daemon() | self.poll_prompts();
		self.hear_fronts();
		self.flush_canvas();
		let heard = self.plugin.events.len();
		// A window out of sight shows none of its panes: frames stop, so
		// their screens acknowledge program frames as they apply them.
		let visible: Vec<u64> = if self.window_shown {
			self.visible()
		} else {
			Vec::new()
		};
		let focus = self.window_focused.then(|| self.focus_id()).flatten();
		let clock = self.surface_clock();
		let clock_ms = clock.now_ms();
		let mut changed = daemon_changed;
		let mut screens = false;
		let mut exits = Vec::new();
		// Agent turns that ended: pane, how.
		let mut turn_ends = Vec::new();
		let mut toasts = Vec::new();
		let mut clipboard = None;
		let mut primary = None;
		enum AlertChange {
			New(u64, Alert, Option<String>),
			StatusWait(u64, Option<String>),
			/// `reported`: by the program itself, not its progress alone.
			Failed {
				pane:     u64,
				detail:   Option<String>,
				reported: bool,
			},
			/// The program now says itself what its progress did.
			SaidFailed(u64),
			RefreshStatus(u64, Alert, String),
			ResolveStatusWait(u64),
		}
		let mut alerts = Vec::new();
		let held = self.held_hosts();
		let clipboard_policy = self.settings.clipboard_policy();
		let hyperlinks = self.settings.hyperlinks != Permission::Deny;
		let tab_activity = self.settings.tab_activity;
		#[cfg(native)]
		let parsed = self.parse_wake();
		for pane in &mut self.panes {
			let Some(term) = pane.term.as_mut() else {
				// Asleep out of sight: its program stopped, but what it
				// finished or failed at stays.
				if pane.hibernated
					&& matches!(pane.signals.status, AttentionState::Working | AttentionState::Waiting)
				{
					self
						.plugin
						.events
						.extend(pane.signals.report(pane.id, AttentionState::Idle));
					changed = true;
				}
				continue;
			};
			if held.contains(&hosts::host_of(pane.id)) {
				continue;
			}
			#[cfg(native)]
			if !Self::prepare_pump(term, clock, clock_ms, parsed.as_ref()) {
				continue;
			}
			#[cfg(wasm)]
			term.set_surface_clock_ms(clock, clock_ms);
			term.set_visible(visible.contains(&pane.id));
			let screen = term.screen_mut();
			screen.set_clipboard_policy(clipboard_policy);
			screen.set_allow_hyperlinks(hyperlinks);
			let listened = term.screen().surfaces().listening();
			screens |= term.pump();
			let events = term.events();
			let seen = focus == Some(pane.id);
			#[cfg(native)]
			let local = hosts::on_this_machine(hosts::host_of(pane.id));
			// A streamed surface frame (not the command's first surface) is
			// the pane's screen alone unless it changed what other views
			// read of the surfaces (below); every other event is state.
			let mut streamed = false;
			use shell_events::{HandleVar, ShellEvent};
			for event in events {
				let classified = shell_events::classify_event(event);
				if matches!(classified, ShellEvent::SurfaceChanged(_))
					&& (pane.surfaced || !term.screen().surfaces().listening())
				{
					streamed = true;
					continue;
				}
				changed = true;
				match classified {
					ShellEvent::HandleVar(var) => {
						let cleared_omp = matches!(var, HandleVar::OmpSession(None));
						let cleared_acp = matches!(var, HandleVar::AcpSession(None));
						pane.commands.handles.apply_var(var);
						if cleared_omp {
							pane.agent.listed_omp_session = None;
						}
						if cleared_acp {
							pane.agent.listed_acp_session = None;
						}
					},
					ShellEvent::Bell => {
						pane.signals.bells += 1;
						if !seen {
							alerts.push(AlertChange::New(pane.id, Alert::Bell, None));
						}
					},
					ShellEvent::TitleChanged { title } => {
						self
							.plugin
							.events
							.push(crate::plugins::Event::Title { pane: pane.id, title: title.clone() });
						pane.title = title;
					},
					ShellEvent::CwdChanged { path, host } => {
						pane.dir.reported = true;
						let Some(path) = path else {
							continue;
						};
						let at = hosts::host_of(pane.id);
						pane.dir.host = host.filter(|h| !hosts::names_machine_of(&self.hosts, at, h));
						self.plugin.events.push(crate::plugins::Event::Cwd {
							pane: pane.id,
							path: path.to_string_lossy().into_owned(),
						});
						// A new directory is read as it comes into sight
						// (`watch_git` below).
						pane.dir.path = path;
						self.prompts.observe(pane.id, &pane.dir.path, None, false);
					},
					// A pane running here (a mirror's shell is the daemon's
					// to observe).
					ShellEvent::PromptState { state, new_prompt } => {
						self
							.prompts
							.observe(pane.id, &pane.dir.path, Some(state), new_prompt);
					},
					ShellEvent::CommandStarted { cmdline, cwd } => {
						pane.commands.handles.command_started();
						pane.agent.listed_acp_session = None;
						self.out.completions.push(Completing::Moved(pane.id));
						self
							.plugin
							.events
							.push(crate::plugins::Event::CommandStarted {
								pane: pane.id,
								line: cmdline.clone(),
								cwd,
							});
						pane.commands.generation = pane
							.commands
							.generation
							.checked_add(1)
							.expect("shell command generation exhausted");
						pane.commands.running =
							Some(Running { line: cmdline, started: stencil_time::clock::instant() });
						pane.commands.run_mark =
							Some((stencil_time::clock::now(), term.screen().command_row()));
						pane.surfaced = false;
						pane.commands.reports = false;
					},
					ShellEvent::SurfaceChanged(_)
						if !pane.surfaced && term.screen().surfaces().listening() =>
					{
						pane.surfaced = true;
						// The command's first surface: the title so far is the
						// shell's (zsh's preexec sets the command line), so the
						// surface's own title stands in until the program sets
						// one. A screen restored with open surfaces had them
						// before this window saw the command start.
						if !listened {
							pane.title.clear();
						}
					},
					ShellEvent::CommandFinished { exit_status, .. } => {
						let _ = pane.commands.handles.command_finished();
						pane.agent.listed_acp_session = None;
						self.out.completions.push(Completing::Moved(pane.id));
						// A program that died mid-work leaves its progress up.
						pane.commands.reports = false;
						pane.signals.progress = None;
						let Some(run) = pane.commands.running.take() else {
							continue;
						};
						Self::refresh_remotes(&mut self.side_groups, pane.id, &pane.dir.path);
						// The command may have committed, staged or checked out.
						#[cfg(native)]
						if local {
							self.git.refresh(&pane.dir.path);
							self.command_refresh.queue(&pane.dir.path, cfg!(hosts));
							#[cfg(hosts)]
							{
								// It may also have made or removed a checkout.
								self.checkout_epoch += 1;
							}
						}
						// On another host: the repository found holding the
						// directory there; a directory found outside one is
						// looked at again, as the command may have made one.
						if !hosts::runs_git_here(hosts::host_of(pane.id)) {
							use stencil_git::{repo::RepoSession, repos::Place};
							let dir = Place::new(hosts::host_of(pane.id), pane.dir.path.clone());
							self.repos.retry(&dir);
							if let Some(root) = self.repos.holding(&dir).map(RepoSession::location) {
								self.repos.refresh(&root);
							}
						}
						let took = stencil_time::clock::since(run.started);
						self
							.plugin
							.events
							.push(crate::plugins::Event::CommandFinished {
								pane:    pane.id,
								line:    run.line.clone(),
								status:  exit_status,
								took_ms: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
							});
						if took >= LONG_COMMAND && !seen {
							let detail = crate::inbox::done_detail(&run.line, exit_status, Some(took));
							alerts.push(AlertChange::New(pane.id, Alert::Done(exit_status), Some(detail)));
							toasts.push(finished_toast(pane.id, &run.line, exit_status, took));
						}
						pane.commands.finished = Some(pane.commands.generation);
						pane.commands.ran.push_front(Ran {
							line: run.line.clone(),
							status: exit_status,
							took,
							at: stencil_time::clock::now(),
							row: pane.commands.run_mark.take().and_then(|(_, row)| row),
						});
						pane.commands.ran.truncate(RAN);
						pane.commands.last = Some(Finished { line: run.line, status: exit_status, took });
					},
					ShellEvent::Notification(n) => {
						let shown = self.settings.notifications
							&& !self
								.filters
								.drops(&self.settings.notification_filters, &n, &mut toasts);
						if !shown {
							continue;
						}
						// A program reporting its status says when it waits
						// or finished (`Event::Status`), which its banner
						// announces: its notices would only repeat that.
						let Some(state) = AttentionState::of_notice(term.screen()) else {
							continue;
						};
						let (text, sub) = attention::notice_text(n);
						if let Some(alert) = state.alert().filter(|_| !seen) {
							let detail = attention::notice_line(&text, &sub);
							alerts.push(AlertChange::New(pane.id, alert, Some(detail)));
						}
						toasts.push(Toast { level: ToastLevel::Info, text, sub, pane: Some(pane.id) });
					},
					ShellEvent::Other(Event::Progress { state, percent }) => {
						pane.signals.progress =
							(state != ProgressState::Unset).then_some((state, percent));
						pane.commands.reports = true;
					},
					ShellEvent::Resume(_) => {},
					ShellEvent::Status(Update { record, entered, mapped }) => {
						pane.commands.reports |= record.is_some();
						// Each state a batch of output went through.
						let reported = AttentionState::of(record.as_ref().map(|r| r.state));
						self
							.plugin
							.events
							.extend(pane.signals.report(pane.id, reported));
						let (state, msg) = record.map_or_default(|r| {
							let state = r.state;
							let text = attention::status_text(r);
							(Some(state), (!text.is_empty()).then_some(text))
						});
						if !entered {
							if state == Some(State::Error) && !mapped {
								alerts.push(AlertChange::SaidFailed(pane.id));
							}
							if let Some(alert) = AttentionState::of(state).alert().filter(|_| !seen) {
								alerts.push(AlertChange::RefreshStatus(
									pane.id,
									alert,
									msg.unwrap_or_default(),
								));
							}
							continue;
						}
						// `record` is the effective status after this event, so
						// clearing a child that reveals another blocker keeps the
						// wait.
						if state != Some(State::Blocked) {
							alerts.push(AlertChange::ResolveStatusWait(pane.id));
						}
						pane.signals.since = state.map(|_| stencil_time::clock::now());
						pane.signals.failure_seen = false;
						if state.is_some_and(State::under_way) {
							// The agent took up the prompt handed to it.
							if pane.agent.prompt.is_none() {
								pane.agent.pending = false;
							}
						} else if !pane.agent.pending {
							// Carly's turn ends when the agent leaves work
							// after taking her prompt.
							pane.agent.carly_turn = false;
						}
						if state == Some(State::Done) {
							pane.signals.turns += 1;
						}
						let end = match state {
							Some(State::Done) => Some(TurnEnd::Done),
							Some(State::Error) => Some(TurnEnd::Failed),
							_ => None,
						};
						// The turn's tools may have committed, staged or
						// checked out.
						#[cfg(native)]
						if local && end.is_some() {
							self.git.refresh(&pane.dir.path);
							self.command_refresh.queue(&pane.dir.path, false);
						}
						// With a prompt waiting, the agent is about to work
						// again: the turn that ended is not the one asked for.
						if let Some(end) = end
							&& pane.agent.prompt.is_none()
							&& !pane.agent.pending
						{
							turn_ends.push((pane.id, end));
						}
						match AttentionState::of(state).alert().filter(|_| !seen) {
							Some(Alert::Waiting) => alerts.push(AlertChange::StatusWait(pane.id, msg)),
							Some(Alert::Failed) => alerts.push(AlertChange::Failed {
								pane:     pane.id,
								detail:   msg,
								reported: !mapped,
							}),
							Some(alert) => alerts.push(AlertChange::New(pane.id, alert, msg)),
							None => {},
						}
					},
					// Only Linux has a primary selection.
					ShellEvent::Other(Event::ClipboardWrite { target, data })
						if target == ClipboardTarget::Clipboard || cfg!(target_os = "linux") =>
					{
						let (mut text, mut html, mut custom) = (None, None, Vec::new());
						for (mime, bytes) in data {
							match Text::from_mime(&mime) {
								Some(Text::Plain) if text.is_none() => text = String::from_utf8(bytes).ok(),
								Some(Text::Html) if html.is_none() => html = String::from_utf8(bytes).ok(),
								_ if mime::is(&mime, tern_surface::OMP_RICHTEXT_MIME)
									&& !custom
										.iter()
										.any(|(kind, _)| kind == tern_surface::OMP_RICHTEXT_FLAVOR) =>
								{
									custom.push((tern_surface::OMP_RICHTEXT_FLAVOR.to_owned(), bytes));
								},
								_ => {},
							}
						}
						let clip = (text.is_some() || html.is_some() || !custom.is_empty())
							.then(|| Clip { text: text.unwrap_or_default(), html, custom });
						// A write already under way when the setting turned
						// to Never still arrives.
						match (self.settings.clipboard_write, clip, target) {
							(Permission::Allow, clip @ Some(_), ClipboardTarget::Clipboard) => {
								clipboard = clip;
							},
							(Permission::Allow, Some(clip), ClipboardTarget::PrimarySelection) => {
								primary = Some(clip.text);
							},
							(Permission::Ask, Some(clip), _) => {
								self.out.copy_asks.push((pane.id, target, clip));
							},
							_ => {},
						}
					},
					ShellEvent::ClipboardRead(request) => {
						term.respond(|s| s.clipboard_read_denied(&request));
					},
					ShellEvent::ClipboardPermission(request) => {
						term
							.respond(|s| s.resolve_clipboard_permission(&request, PermissionAnswer::Deny));
					},
					// Only the window showing the focused pane answers (the
					// daemon never does); unanswered, the widget falls back to
					// the shell's own listing.
					ShellEvent::Other(Event::Completion(request))
						if seen && self.settings.native_completion =>
					{
						term.write(&stencil_term::completion::ack(request.id));
						self
							.out
							.completions
							.push(Completing::Asked { pane: pane.id, request });
					},
					ShellEvent::Other(Event::CompletionEnded(id)) if seen => {
						self
							.out
							.completions
							.push(Completing::Ended { pane: pane.id, id });
					},
					ShellEvent::Other(Event::CompletionFound(found)) if seen => {
						self
							.out
							.completions
							.push(Completing::Found { pane: pane.id, found });
					},
					ShellEvent::TransferRequest(request) => {
						term.respond(|s| s.permit_transfer(&request.id, false));
					},
					ShellEvent::Other(Event::MediaNamed(named)) => {
						self.out.named_media.push((pane.id, named));
					},
					ShellEvent::CloseNotification(_)
					| ShellEvent::SurfaceChanged(_)
					| ShellEvent::Other(_) => {},
				}
			}
			// `Event::Status` follows the current record alone; a tab's line
			// can be another one's (`attention::read_first`).
			let records = term.screen().status();
			if tab_activity && pane.signals.records != records.revision() {
				pane.signals.records = records.revision();
				let line = attention::line_hash(records);
				changed |= std::mem::replace(&mut pane.signals.line, line) != line;
			}
			if streamed {
				if pane
					.surface_facts
					.as_ref()
					.is_some_and(|f| f.holds(term, tab_activity))
				{
					screens = true;
				} else {
					pane.surface_facts = Some(SurfaceFacts::of(term, tab_activity));
					changed = true;
				}
			}
			if let Some(status) = term.exit_status() {
				// A chat surface or the shell's running command can be
				// the only sign this was an agent. Both go away below.
				exits.push((pane.id, status, pane.is_agent()));
				let term = pane.term.as_mut().expect("the exiting terminal");
				term.screen_mut().close_live_surfaces();
				term.screen_mut().program_exited();
				if pane.handing_over() {
					pane.recover_wake_input();
				}
				pane.ended = pane.term.take();
				pane.program_ended();
				alerts.push(AlertChange::ResolveStatusWait(pane.id));
				changed = true;
			} else {
				changed |= pane.replay_wake_input();
			}
			// A screen taken from the daemon (attached, reconnected, woken)
			// and an exit change the status without an event above. A
			// sleeping pane's screen keeps the last report of a program that
			// no longer runs.
			let state = pane
				.state()
				.filter(|state| !(pane.hibernated && state.under_way()));
			let news = pane.signals.report(pane.id, AttentionState::of(state));
			changed |= news.is_some();
			self.plugin.events.extend(news);
		}
		#[cfg(native)]
		self.poll_command_refresh();
		screens |= self.pump_mirrors(&visible, &held, clock);
		for (pane, end) in turn_ends {
			// Only an agent's turns: other programs report status too.
			if self.pane(pane).is_some_and(Pane::is_agent) {
				self
					.plugin
					.events
					.push(crate::plugins::Event::AgentFinished { pane, end });
			}
		}
		changed |= crate::plugins::ops::agents::poll(self);
		self.hook_here(heard, &exits);
		screens |= self.retry_lens_views(Instant::now());
		for (id, status, was_agent) in exits {
			tracing::debug!(id, status, "pane program exited");
			let pane = self.pane(id);
			let unsent = pane.is_some_and(|p| p.unsent.is_some());
			if pane.is_some_and(|p| p.exited.is_none()) {
				self
					.plugin
					.events
					.push(crate::plugins::Event::PaneExited { pane: id, status });
			}
			if was_agent {
				self
					.plugin
					.events
					.push(crate::plugins::Event::AgentFinished { pane: id, end: TurnEnd::Exited });
			}
			if !unsent && self.end_session_on_success(id, status) {
				continue;
			}
			let kept = unsent || (!self.is_terminal_glimpse(id) && self.keeps_open(id));
			// In sight (drawn in the window that has the keys), the pane's own
			// card says how it ended: a toast would say it twice.
			let in_sight = status != 0 && self.window_focused && self.drawn(id);
			// A reconnect or a launch hears of an old failure again. The
			// window that started a pane never hears its first instance.
			let news = status != 0
				&& self
					.client_of(id)
					.and_then(crate::daemon::client::Client::run)
					.zip(self.pane(id))
					.map(|(run, pane)| Exit {
						run,
						pane: hosts::native(id),
						instance: pane.instance.max(1),
					})
					.is_none_or(|exit| self.exits.tell(exit));
			if status == 0 && !kept {
				self.close_pane(id);
			} else if let Some(place) = self.pane(id).map(|p| self.place(p).label)
				&& let Some(pane) = self.pane_mut(id)
			{
				pane.exited = Some(status);
				pane.agent.prompt = None;
				pane.agent.pending = false;
				pane.agent.error = None;
				pane.agent.carly_turn = false;
				// A kept-open pane whose program succeeded just stays to be read.
				if !news {
					continue;
				}
				if focus != Some(id) {
					alerts.push(AlertChange::New(
						id,
						Alert::Exited(status),
						Some(crate::inbox::exited_detail(status, &place)),
					));
				}
				if in_sight {
					continue;
				}
				let what = if pane.plugin.is_some() {
					"Block"
				} else {
					"Shell"
				};
				toasts.push(Toast {
					level: ToastLevel::Error,
					text:  stencil_i18n::tr!(
						"cli.session_poll.exited_with",
						what = stencil_i18n::Arg::display(&what),
						status = stencil_i18n::Arg::display(&status),
					),
					sub:   place,
					pane:  Some(id),
				});
			}
		}
		for change in alerts {
			match change {
				AlertChange::New(id, alert, detail) => {
					let detail = detail
						.or_else(|| self.pane(id).map(Pane::label))
						.unwrap_or_default();
					self.record(id, alert, detail);
				},
				AlertChange::StatusWait(id, detail) => self.record_status_wait(id, detail),
				AlertChange::Failed { pane: id, detail, reported } => {
					let unseen = self.failed_unseen(id);
					let Some(pane) = self.pane_mut(id) else {
						continue;
					};
					// Progress failing does not unsay a report still unseen.
					let signals = &mut pane.signals;
					signals.said_failed = reported || (unseen && signals.said_failed);
					let detail = detail.unwrap_or_else(|| pane.label());
					self.record(id, Alert::Failed, detail);
				},
				AlertChange::SaidFailed(id) => {
					if let Some(pane) = self.pane_mut(id) {
						pane.signals.said_failed = true;
					}
				},
				AlertChange::RefreshStatus(id, alert, detail) => {
					self.inbox.refresh_status(id, alert, detail);
				},
				AlertChange::ResolveStatusWait(id) => {
					self.resolve_wait(id, crate::inbox::Kind::StatusWait);
				},
			}
		}
		#[cfg(native)]
		{
			changed |= self.poll_passwords(focus, &held);
		}
		self.exits.save();
		if clipboard.is_some() {
			self.out.clipboard = clipboard;
		}
		if primary.is_some() {
			self.out.primary = primary;
		}
		#[cfg(native)]
		if let Some(error) = crate::settings::save_failure() {
			toasts.push(unsaved_toast(error));
			changed = true;
		}
		self.out.toasts.extend(toasts);
		// Routed windows drain git independently; headless sessions still
		// get every result through this full poll.
		let git_changed = self.wakes.bus.is_none() && self.poll_git();
		changed |= git_changed;
		changed |= self.themes.poll();
		changed |= self.follow_relay_switch();
		#[cfg(desktop)]
		{
			changed |= self.agents.poll();
		}
		self.release_screens();
		#[cfg(native)]
		self.poll_backlog_later();
		if changed {
			if !git_changed {
				self.touch();
			}
			Polled::State
		} else if screens {
			Polled::Screens
		} else {
			Polled::Nothing
		}
	}
}
