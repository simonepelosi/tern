//! Hosted Carlys ([`crate::daemon::omp::OmpRequest::Agent`]): one omp agent per
//! actor and window key, held by a client's omp session, parked when its
//! holder goes and adopted by the next.

use super::*;

/// The user's omp gateway and the hosted Carlys.
#[cfg(hosts)]
pub(super) struct Agents {
	/// The user's `omp auth-gateway stdio`, shared by every client's omp
	/// session posts (`None` until the first).
	#[cfg(hosts)]
	pub(super) omp:            Option<stencil_git::omp::Omp>,
	/// Builds the gateway's omp command (the user's omp; tests stand one in).
	#[cfg(hosts)]
	pub(super) omp_launcher:   stencil_git::omp::Launcher,
	/// Hosted Carlys someone holds.
	#[cfg(hosts)]
	pub(super) carlys:         HashMap<CarlyKey, Hosted>,
	/// Hosted Carlys whose holder went, for a reconnect to adopt.
	#[cfg(hosts)]
	pub(super) parked_carlys:  park::Parked<CarlyKey, Hosted>,
	/// Builds hosted Carlys' omp command (tests stand one in).
	#[cfg(hosts)]
	pub(super) carly_launcher: tern_carly::Launcher,
	/// Where hosted Carlys keep their files (`None`: no config or cache
	/// folder).
	#[cfg(hosts)]
	pub(super) carly_dirs:     Option<CarlyDirs>,
}

/// Most omp sessions one client may hold a hosted Carly through.
#[cfg(hosts)]
pub(super) const MAX_CARLY_SESSIONS: usize = 1;

/// Most live hosted Carlys per daemon: each holds an omp child of hundreds
/// of megabytes until it idles out.
#[cfg(hosts)]
pub(super) const MAX_HOSTED: usize = 8;

/// How long a hosted Carly nobody holds stays parked.
#[cfg(hosts)]
pub(super) const CARLY_PARK: Duration = Duration::from_mins(10);

/// Most parked hosted Carlys (the oldest is retired first).
#[cfg(hosts)]
pub(super) const CARLY_PARKED: usize = 8;

/// Most bytes of a hosted Carly's replies kept for a reconnect.
#[cfg(hosts)]
pub(super) const CARLY_BACKLOG: usize = 1 << 20;

/// A hosted Carly's key: who acts and the window key.
#[cfg(hosts)]
pub(super) type CarlyKey = (crate::daemon::identity::Actor, String);

/// A hosted Carly ([`crate::daemon::omp::OmpRequest::Agent`]).
#[cfg(hosts)]
pub(super) struct Hosted {
	/// Her thread.
	pub(super) worker:  tern_carly::worker::Worker,
	/// The client and omp session holding her.
	pub(super) holder:  (u64, u64),
	/// The last reply number sent.
	pub(super) seq:     u64,
	/// The replies sent, for a reconnect to pick up after what it saw.
	pub(super) backlog: park::Backlog,
}

/// Where hosted Carlys keep their files: the memory (`config/carly`) and
/// Tern's Carly cache folder (`cache/Tern/carly`).
#[cfg(hosts)]
#[derive(Clone, Debug)]
pub(super) struct CarlyDirs {
	/// The memory workspace.
	pub(super) workspace: PathBuf,
	/// The cache folder.
	pub(super) cache:     PathBuf,
}

/// Sends hosted Carly's `reply` to her holder: a
/// [`Reply::Events`](tern_carly::remote::Reply::Events) gets the next
/// number and is kept in her backlog.
#[cfg(hosts)]
pub(super) fn carly_deliver(
	hosted: &mut Hosted,
	tx: &Outbox,
	mut reply: tern_carly::remote::Reply,
) {
	let numbered = if let tern_carly::remote::Reply::Events { seq, .. } = &mut reply {
		hosted.seq += 1;
		*seq = hosted.seq;
		Some(hosted.seq)
	} else {
		None
	};
	let json = match serde_json::to_string(&crate::daemon::omp::OmpReply::Agent(reply)) {
		Ok(json) => json,
		Err(error) => {
			tracing::warn!(%error, "cannot encode a Carly reply");
			return;
		},
	};
	if let Some(seq) = numbered {
		hosted.backlog.push(seq, Bytes::from(json.clone()));
	}
	queue(tx, &Reply::Omp { id: hosted.holder.1, json });
}

/// Sends a window that (re)opened hosted Carly what it missed: her replies
/// after `seen`, or for a new window process (`None`) only the host calls
/// still waiting on a window (replaying answered ones would run tools
/// twice; the conversation shows again through her history).
#[cfg(hosts)]
pub(super) fn carly_catch_up(hosted: &mut Hosted, tx: &Outbox, seen: Option<u64>) {
	use tern_carly::{Event, remote::Reply as CarlyReply};

	let Some(seen) = seen else {
		drop(hosted.worker.take());
		let calls = hosted.worker.pending_calls();
		if !calls.is_empty() {
			let events = calls.into_iter().map(Event::Call).collect();
			let state = hosted.worker.state();
			carly_deliver(hosted, tx, CarlyReply::Events { seq: 0, events, state });
		}
		return;
	};
	let id = hosted.holder.1;
	for (_, json) in hosted.backlog.after(seen) {
		if let Ok(json) = std::str::from_utf8(json) {
			queue(tx, &Reply::Omp { id, json: json.to_owned() });
		}
	}
}

/// `text` as one path component: letters, digits, `-` and `_` kept, the
/// rest `_`.
#[cfg(hosts)]
pub(super) fn sanitized(text: &str) -> String {
	text
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || c == '-' {
				c
			} else {
				'_'
			}
		})
		.collect()
}

/// The folder of `actor`'s hosted Carlys' state: their principal, method
/// and user.
#[cfg(hosts)]
pub(super) fn actor_dir(actor: &crate::daemon::identity::Actor) -> String {
	sanitized(&format!("{}-{:?}-{}", actor.principal, actor.method, actor.user))
}

impl Daemon {
	/// Hands client `from`'s omp session `id` a request for its hosted
	/// Carly: [`Request::Open`](tern_carly::remote::Request::Open) holds
	/// her ([`Self::carly_open`]); the rest go to her worker when this
	/// session holds her, and are dropped otherwise.
	#[cfg(hosts)]
	pub(super) fn carly_request(
		&mut self,
		from: u64,
		id: u64,
		mut request: tern_carly::remote::Request,
	) {
		use tern_carly::remote::Request as CarlyRequest;

		// A browser or phone without an override inherits this host's
		// selector. An explicit @smol is different from leaving it unset.
		let selector = match &mut request {
			CarlyRequest::Open(open) => Some(&mut open.model),
			CarlyRequest::SetModel(model) => Some(model),
			_ => None,
		};
		if let Some(model) = selector
			&& model.is_empty()
			&& let Some(dirs) = &self.agents.carly_dirs
		{
			let config = dirs
				.workspace
				.parent()
				.expect("Carly lives under the host config");
			crate::settings::Settings::load_from(config)
				.carly
				.model()
				.clone_into(model);
		}
		if let CarlyRequest::Open(open) = request {
			self.carly_open(from, id, open);
			return;
		}
		if let Some(hosted) = self
			.agents
			.carlys
			.values()
			.find(|hosted| hosted.holder == (from, id))
		{
			hosted.worker.send(request);
		} else {
			tracing::warn!(from, id, "a Carly request from a session not holding her");
		}
	}

	/// Client `from`'s omp session `id` holds the hosted Carly of its user
	/// and window key: the one held elsewhere when `open.take` says so (the
	/// old holder hears [`Reply::Taken`](tern_carly::remote::Reply)), else
	/// the parked one, else a new one (at most [`MAX_HOSTED`] live). The
	/// window then hears what it missed: the replies after `open.seen`, or
	/// for a new window process only the host calls still unanswered.
	#[cfg(hosts)]
	pub(super) fn carly_open(&mut self, from: u64, id: u64, open: tern_carly::remote::Open) {
		use tern_carly::remote::{Reply as CarlyReply, Request as CarlyRequest, State};

		use crate::daemon::omp::OmpReply;

		let Some(client) = self.clients.get(&from) else {
			return;
		};
		let tx = client.conn.tx.clone();
		let say = |reply: CarlyReply| send_omp(&tx, id, &OmpReply::Agent(reply));
		if !client.conn.kind.is_window() {
			say(CarlyReply::Failed(String::from("Only windows talk to Carly")));
			return;
		}
		let key: CarlyKey = (client.conn.identity.actor(), client.key.window.clone());
		let Some(dirs) = self.agents.carly_dirs.clone() else {
			say(CarlyReply::Failed(String::from("This host has no folder to keep Carly's files in")));
			return;
		};
		let workspace = dirs.workspace.display().to_string();
		let held_elsewhere = self
			.agents
			.carlys
			.iter()
			.filter(|(held, hosted)| hosted.holder.0 == from && hosted.holder.1 != id && **held != key)
			.count();
		if held_elsewhere >= MAX_CARLY_SESSIONS {
			say(CarlyReply::Failed(String::from("This window already holds a Carly")));
			return;
		}
		let seen = open.seen;
		if let Some(hosted) = self.agents.carlys.get_mut(&key) {
			if hosted.holder.0 != from {
				if !open.take {
					say(CarlyReply::Elsewhere);
					return;
				}
				// The old holder's microphone and speaker go with it.
				hosted.worker.drop_voice();
				if let Some(old) = self.clients.get(&hosted.holder.0) {
					send_omp(&old.conn.tx, hosted.holder.1, &OmpReply::Agent(CarlyReply::Taken));
				}
			}
			hosted.holder = (from, id);
			let state = hosted.worker.state();
			say(CarlyReply::Opened { workspace, fresh: false, state });
			carly_catch_up(hosted, &tx, seen);
			hosted.worker.send(CarlyRequest::Open(open));
			self.carly_events(&key);
			return;
		}
		if let Some((mut hosted, backlog)) = self.agents.parked_carlys.adopt(&key) {
			let missed = seen.is_some_and(|seen| {
				seen < hosted.seq
					&& backlog
						.after(seen)
						.next()
						.is_none_or(|(at, _)| *at != seen + 1)
			});
			if backlog.overflowed() || missed {
				// What the window missed is gone: she starts over.
				retire(vec![hosted]);
			} else {
				hosted.backlog = backlog;
				hosted.holder = (from, id);
				hosted.worker.set_lease(true);
				let state = hosted.worker.state();
				say(CarlyReply::Opened { workspace, fresh: false, state });
				carly_catch_up(&mut hosted, &tx, seen);
				hosted.worker.send(CarlyRequest::Open(open));
				self.agents.carlys.insert(key.clone(), hosted);
				self.carly_events(&key);
				return;
			}
		}
		if self.agents.carlys.len() >= MAX_HOSTED {
			say(CarlyReply::Failed(String::from("Too many Carly windows on this host")));
			return;
		}
		match self.carly_spawn(&key, &dirs, open) {
			Ok(worker) => {
				worker.set_lease(true);
				say(CarlyReply::Opened { workspace, fresh: true, state: State::default() });
				self.agents.carlys.insert(key, Hosted {
					worker,
					holder: (from, id),
					seq: 0,
					backlog: park::Backlog::new(CARLY_BACKLOG),
				});
			},
			Err(error) => say(CarlyReply::Failed(stencil_i18n::tr!(
				"daemon.server_carly.start_carly",
				error = stencil_i18n::Arg::display(&error),
			))),
		}
	}

	/// A new hosted Carly for `key`, her state in her actor's folder of
	/// `dirs`, her wake noting [`Note::Carly`].
	#[cfg(hosts)]
	pub(super) fn carly_spawn(
		&self,
		key: &CarlyKey,
		dirs: &CarlyDirs,
		open: tern_carly::remote::Open,
	) -> io::Result<tern_carly::worker::Worker> {
		let name = if key.1.is_empty() {
			"main"
		} else {
			key.1.as_str()
		};
		let hosted = tern_carly::worker::Hosted {
			launcher:  Arc::clone(&self.agents.carly_launcher),
			workspace: dirs.workspace.clone(),
			state:     dirs
				.cache
				.join("hosted")
				.join(actor_dir(&key.0))
				.join(sanitized(name)),
			schedule:  dirs.workspace.join("schedule.json"),
			runs:      dirs.cache.join("runs.json"),
			lease:     dirs
				.cache
				.join("owners")
				.join(format!("{}.lock", sanitized(name))),
			idle:      tern_carly::IDLE,
		};
		let notes = Arc::clone(&self.notes);
		let woken = key.clone();
		let wake = stencil_thread::Wake::new(move || {
			notes.send(Note::Carly(woken.clone()));
		});
		tern_carly::worker::Worker::spawn(hosted, open, wake)
	}

	/// Sends the holder of hosted Carly `key` what her worker queued, each
	/// [`Reply::Events`](tern_carly::remote::Reply::Events) numbered and
	/// kept in her backlog.
	#[cfg(hosts)]
	pub(super) fn carly_events(&mut self, key: &CarlyKey) {
		let Some(hosted) = self.agents.carlys.get_mut(key) else {
			return;
		};
		let Some(client) = self.clients.get(&hosted.holder.0) else {
			return;
		};
		for reply in hosted.worker.take() {
			carly_deliver(hosted, &client.conn.tx, reply);
		}
	}

	/// Lets go of the hosted Carlys whose holder `held` says: each parks
	/// (`park`) for a reconnect to adopt, releasing her lease, or is retired.
	#[cfg(hosts)]
	pub(super) fn carly_release(&mut self, held: impl Fn((u64, u64)) -> bool, park: bool) {
		for (key, mut hosted) in self
			.agents
			.carlys
			.extract_if(|_, hosted| held(hosted.holder))
		{
			if !park {
				retire(vec![hosted]);
				continue;
			}
			hosted.worker.set_lease(false);
			// The call's microphone and speaker went with the holder.
			hosted.worker.drop_voice();
			// Only what was dropped while parked loses a resume: start the
			// parked backlog from what the live one kept.
			let mut backlog = park::Backlog::new(CARLY_BACKLOG);
			for (seq, bytes) in hosted.backlog.after(0) {
				backlog.push(*seq, bytes.clone());
			}
			hosted.backlog = park::Backlog::new(0);
			if let Some(old) = self.agents.parked_carlys.park(key, hosted, backlog) {
				retire(vec![old]);
			}
		}
	}

	/// Retires hosted Carlys parked past [`CARLY_PARK`]: dropping a worker
	/// reaps her omp.
	#[cfg(hosts)]
	pub(super) fn sweep_carlys(&mut self) {
		if !self.agents.parked_carlys.is_empty() {
			retire(self.agents.parked_carlys.sweep(Instant::now()));
		}
	}
}
