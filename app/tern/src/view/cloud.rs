//! Send to cloud in the window: a local tab moves to an E2B sandbox.
//!
//! The tab menu's Send to cloud (and the palette's, on the active tab) sends
//! the whole tab: its checkouts, every pane's place in them and its omp
//! conversations ([`crate::cloud::tab`]). Programs other than shells and omp
//! stop here and start fresh there, which the user confirms first; omp panes
//! mid-turn ask whether to send now or wait. The progress pill follows
//! [`Job`]. Adoption persists the sandbox and host, opens the tab on the
//! machine (each omp pane resuming its conversation) and closes it here; a
//! send that fails resumes the omp panes it ended here. Keepers extend
//! connected machines and forget machines absent from a successful list.
//! Bring back restores the recorded tab locally before discarding or pausing
//! its machine. Disconnecting asks to discard the machine and its unpushed
//! work. `cloud …` scenarios show the pill offline.
//!
//! Set up cloud environment… (the palette, the Cloud environment sheet's Set
//! up / Fix with agent, a Send's no-environment notice) starts a discovery
//! ([`crate::cloud::discover`]): after asking once to send the model sign-ins
//! when they don't go by default, a job sends the checkout's default branch
//! tip to a fresh machine whose tab opens here running omp on the prompt,
//! the local tab staying put. While that machine exists its draft is read
//! every few seconds; the first valid one opens the sheet ("Draft ready"),
//! an invalid one says why once per content. Once the sheet saves it the
//! reading stops and the user decides whether the machine goes.

use std::{
	collections::BTreeSet,
	convert::Infallible,
	path::{Path, PathBuf},
};

use stencil_harness::{CommandError, Settle};
use stencil_i18n::tr;
use stencil_kit::ToastLevel;
use stencil_ui::{Document, NodeId, RetainedComponent, Sheet, sheet, ui};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

use super::{
	Tern, account, ask,
	reactive::{self, Change, Phase, Reaction},
	services::Capability,
};
use crate::{
	cloud::{
		discover::{Discovered, Next, Pickup, Poller},
		environment::ProjectKey,
		job::{Answer, Ended, Event, Job, Mode, Order, Ready, Step},
		keeper::Keeper,
		machines::{Machine, ProviderId, Store},
		provider::Provider,
		tab::{self, Plan, Seen},
	},
	daemon::remote::{self, HostSpec},
	gitinfo,
	session::{
		Launch, Session,
		hosts::{self, HostId, HostState, LOCAL, Start},
	},
	settings::cloud::{MachineSize, Provider as Choice},
};

/// The window's cloud jobs, saved machines and progress pills.
#[derive(Default)]
pub struct View {
	wake:      stencil_thread::Wake,
	job:       Option<Job>,
	back:      Option<crate::cloud::back::Job>,
	returning: Option<(u64, bool, Machine)>,
	/// The tab the running send carries.
	sending:   Option<u64>,
	/// The omp panes the running send ended ([`Event::End`]), resumed here
	/// when it stops short.
	ended:     Vec<Ended>,
	keepers:   Vec<Lease>,
	store:     Option<Store>,
	machines:  Vec<Machine>,
	step:      Option<String>,
	scripted:  Option<String>,
	/// The discovery the window follows: its job, then its machine's draft.
	discovery: Option<Discovery>,
	/// The size the tab menu's tile picked for the send being confirmed
	/// ([`start_sized`]); `None`: [`recommended`].
	picked:    Option<MachineSize>,
}

/// A discovery: what it sets up and, once its machine is ready, the draft.
struct Discovery {
	/// The checkout whose environment omp drafts.
	root:    PathBuf,
	/// Its project, once the machine is ready.
	project: Option<ProjectKey>,
	/// Its machine (provider, sandbox), once ready.
	machine: Option<(ProviderId, String)>,
	/// Reads the draft while the machine exists, until the sheet saves it.
	poller:  Option<Poller>,
	/// What became of the draft.
	pickup:  Pickup,
}

struct Lease {
	provider:        ProviderId,
	keeper:          Keeper,
	connected:       Vec<String>,
	pause_after_min: u32,
}

pub(in crate::view) const CLOUD: Sheet = sheet!("../../styles/cloud.css", effects);

pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.stage.root();
	// Signing in can unlock a saved machine before any cloud reply arrives.
	app.subscribe(owner, &[Capability::Cloud, Capability::Account], poll);
	reactive::install::<View>(&mut app.ui, owner, ());
	super::update::mount_pills::<ProgressPill>(app);
}

/// Loads saved machines and starts their keepers once the window can be woken.
pub fn attach(app: &mut Tern, wake: stencil_thread::Wake) {
	app.desktop.cloud.wake = wake;
	match Store::load() {
		Ok(store) => {
			app.desktop.cloud.machines = store.records().to_vec();
			app.desktop.cloud.store = Some(store);
		},
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_load_cloud_machines"),
			&error.to_string(),
		),
	}
	start_keepers(app);
}

fn provider_for(
	app: &Tern,
	id: &ProviderId,
) -> Result<Provider, crate::cloud::provider::ProviderError> {
	let mut settings = app.session.settings.cloud.clone();
	match id {
		ProviderId::Stencil => settings.provider = Choice::Stencil,
		ProviderId::SelfHosted { api } => {
			settings.provider = Choice::SelfHosted;
			settings.self_hosted.api_url.clone_from(api);
		},
	}
	let access = account::access(app).filter(|_| account::signed_in(app));
	Provider::new(&settings, access)
}

fn start_keepers(app: &mut Tern) {
	let wake = app.desktop.cloud.wake.clone();
	let mut ids: Vec<ProviderId> = app
		.desktop
		.cloud
		.machines
		.iter()
		.map(|m| m.provider.clone())
		.collect();
	if let Ok(provider) = Provider::new(
		&app.session.settings.cloud,
		account::access(app).filter(|_| account::signed_in(app)),
	) {
		ids.push(provider.id);
	}
	for id in ids {
		if app
			.desktop
			.cloud
			.keepers
			.iter()
			.any(|lease| lease.provider == id)
		{
			continue;
		}
		let Ok(provider) = provider_for(app, &id) else {
			continue;
		};
		match Keeper::start(provider, wake.clone()) {
			Ok(keeper) => app.desktop.cloud.keepers.push(Lease {
				provider: id,
				keeper,
				connected: Vec::new(),
				pause_after_min: app.session.settings.cloud.pause_after_min,
			}),
			Err(error) => tracing::warn!(%error, "cannot start cloud keeper"),
		}
	}
}

/// Whether the active tab can be sent ([`unavailable`]).
pub fn available(app: &Tern) -> bool {
	unavailable(app).is_none()
}

/// Why the active tab can't be sent now, as the tab menu's tooltip says
/// it; `None` when it can.
pub fn unavailable(app: &Tern) -> Option<String> {
	if app.desktop.cloud.job.is_some() || app.desktop.cloud.back.is_some() {
		return Some(tr!("stage.cloud.a_send_to_cloud_is_under_way").into_owned());
	}
	if app.session.settings.cloud.provider == Choice::Stencil && !account::signed_in(app) {
		return Some(tr!("stage.cloud.sign_in_to_stencil_to_send_to").into_owned());
	}
	let Some(tab) = app.session.tab() else {
		return Some(tr!("stage.cloud.no_tab_to_send").into_owned());
	};
	if hosts::host_of(tab.space) != LOCAL {
		return Some(tr!("stage.cloud.only_a_tab_on_this_computer_can").into_owned());
	}
	if plan(app, tab.id).is_none() {
		return Some(tr!("stage.cloud.no_pane_of_this_tab_is_in").into_owned());
	}
	None
}

/// The recorded machine running the active tab.
pub fn back_machine(app: &Tern) -> Option<&Machine> {
	let tab = app.session.tab()?;
	machine_of(app, hosts::host_of(tab.space))
}

/// Why the cloud tab cannot return right now.
pub fn back_unavailable(app: &Tern) -> Option<String> {
	use crate::cloud::back::TabAvailability;
	let tab = if app.session.tab().is_none() {
		TabAvailability::Missing
	} else if back_machine(app).is_some() {
		TabAvailability::Recorded
	} else {
		TabAvailability::Unrecorded
	};
	crate::cloud::back::unavailable(
		app.desktop.cloud.job.is_some() || app.desktop.cloud.back.is_some(),
		tab,
	)
}

/// Confirms whether the returned machine is discarded or kept paused.
pub fn bring_back(app: &mut Tern) {
	if let Some(why) = back_unavailable(app) {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("stage.cloud.couldn_t_bring_back_from_cloud"),
			&why,
		);
		return;
	}
	let Some(tab) = app.session.tab() else { return };
	let id = tab.id;
	let name = tab
		.name
		.clone()
		.unwrap_or_else(|| back_machine(app).unwrap().name.clone());
	ask::bring_back(app, id, &name);
}

/// Starts the confirmed return of tab `id`.
pub fn return_tab(app: &mut Tern, id: u64, discard: bool) {
	if app.desktop.cloud.job.is_some() || app.desktop.cloud.back.is_some() {
		return;
	}
	let Some(tab) = app.session.tab_by_id(id) else {
		return;
	};
	let host = hosts::host_of(tab.space);
	let panes = tab.root.leaves();
	let Some(machine) = machine_of(app, host).cloned() else {
		return;
	};
	let provider = match provider_for(app, &machine.provider) {
		Ok(provider) => provider,
		Err(error) => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.cloud.couldn_t_bring_back_from_cloud"),
				&error.to_string(),
			);
			return;
		},
	};
	let wake = app.desktop.cloud.wake.clone();
	let order = crate::cloud::back::Order {
		machine: machine.clone(),
		provider,
		panes,
		git: app.session.settings.git.git_config(),
		include: app.session.settings.cloud.include.clone(),
	};
	match crate::cloud::back::Job::start(order, wake) {
		Ok(job) => {
			app.desktop.cloud.back = Some(job);
			app.desktop.cloud.scripted = None;
			app.desktop.cloud.returning = Some((id, discard, machine));
			app.desktop.cloud.step =
				Some(tr!("stage.cloud.bringing_tab_back_from_cloud").into_owned());
		},
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_bring_back_from_cloud"),
			&error.to_string(),
		),
	}
	app.render();
}

/// What tab `id` sends: its panes as the window sees them; `None` without a
/// pane in a git checkout.
fn plan(app: &Tern, id: u64) -> Option<Plan> {
	let s = &app.session;
	let tab = s.tab_by_id(id)?;
	let home = crate::session::home_dir();
	tab::plan(
		&tab.root,
		tab.focus,
		tab.name.clone(),
		tab.color,
		tab.limits,
		Some(home.as_path()),
		|id| {
			let pane = s.pane(id)?;
			// A shell inside `ssh` reports the other machine's directories.
			let cwd = if pane.dir.host.is_some() {
				home.clone()
			} else {
				pane.dir.path.clone()
			};
			let program = if pane.body.is_program() {
				pane
					.commands
					.running
					.as_ref()
					.map(|r| r.line.clone())
					.filter(|line| !line.trim().is_empty())
					.or_else(|| pane.agent.command.clone())
					// omp's conversation travels.
					.filter(|_| pane.program_name() != "omp")
			} else {
				Some(pane.label())
			};
			Some(Seen { id, root: gitinfo::root_of(&cwd), cwd, program })
		},
	)
}

/// The size Send to cloud asks for tab `limits` when the user picks none:
/// the smallest that fits them, else the Machine size setting.
pub fn recommended(app: &Tern, limits: crate::limits::Limits) -> MachineSize {
	tab::size_for(limits, app.session.settings.cloud.size)
}

/// Sends the active tab to a new machine of the [`recommended`] size,
/// first confirming the programs that stop here; reports why it can't go.
pub fn start(app: &mut Tern) {
	start_sized(app, None);
}

/// [`start`] on a machine of size `picked` (the tab menu's size tiles);
/// `None`: the [`recommended`] size.
pub fn start_sized(app: &mut Tern, picked: Option<MachineSize>) {
	app.desktop.cloud.picked = picked;
	if let Some(why) = unavailable(app) {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("stage.cloud.couldn_t_send_to_cloud"),
			&why,
		);
		return;
	}
	let Some(id) = app.session.tab().map(|t| t.id) else {
		return;
	};
	let Some(plan) = plan(app, id) else {
		return;
	};
	if plan.programs.is_empty() {
		send(app, id);
	} else {
		ask::send_programs(app, id, &plan.programs);
	}
}

/// Sends tab `id` (its programs confirmed) to a new machine of the size
/// [`start_sized`] picked, else sized for its resource ceilings.
pub fn send(app: &mut Tern, id: u64) {
	let picked = app.desktop.cloud.picked.take();
	if app.desktop.cloud.job.is_some() || app.desktop.cloud.back.is_some() {
		return;
	}
	let Some(plan) = plan(app, id) else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("stage.cloud.send_to_cloud_needs_a_pane_in"),
			"",
		);
		return;
	};
	let access = account::access(app).filter(|_| account::signed_in(app));
	let mut settings = app.session.settings.cloud.clone();
	settings.size = picked.unwrap_or_else(|| tab::size_for(plan.limits, settings.size));
	let provider = match Provider::new(&settings, access) {
		Ok(provider) => provider,
		Err(error) => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.cloud.couldn_t_send_to_cloud"),
				&error.to_string(),
			);
			return;
		},
	};
	let Some(local) = app.session.screen_client(LOCAL).cloned() else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_send_to_cloud"),
			&tr!("stage.cloud.this_computer_s_session_daemon_isn_t"),
		);
		return;
	};
	let wake = app.desktop.cloud.wake.clone();
	let order = Order {
		plan,
		provider,
		picked,
		include: settings.include,
		github: settings.github,
		sign_ins: settings.send_sign_ins,
		git: app.session.settings.git.git_config(),
		local,
		mode: Mode::Send,
	};
	let name = order.plan.name();
	match Job::start(order, wake) {
		Ok(job) => {
			app.desktop.cloud.step = Some(describe(&name, &Step::Packing));
			app.desktop.cloud.job = Some(job);
			app.desktop.cloud.scripted = None;
			app.desktop.cloud.sending = Some(id);
			app.desktop.cloud.ended.clear();
		},
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_send_to_cloud_2", name = AsRef::<str>::as_ref(&name)),
			&error.to_string(),
		),
	}
	start_keepers(app);
	app.render();
}

/// Why a discovery can't start now; `None` when it can.
pub fn discover_unavailable(app: &Tern) -> Option<String> {
	if app.desktop.cloud.job.is_some() || app.desktop.cloud.back.is_some() {
		return Some(tr!("stage.cloud.a_send_to_cloud_is_under_way").into_owned());
	}
	if app.session.settings.cloud.provider == Choice::Stencil && !account::signed_in(app) {
		return Some(tr!("stage.cloud.sign_in_to_stencil_to_use_stencil").into_owned());
	}
	None
}

/// Whether the palette offers Set up cloud environment…: where Cloud
/// environment… is offered, while no send runs.
pub fn discover_available(app: &Tern) -> bool {
	super::cloud_env::available(app) && discover_unavailable(app).is_none()
}

/// The palette's Set up cloud environment…: discovery for the focused
/// pane's checkout.
pub fn set_up(app: &mut Tern) {
	let Some(root) = super::cloud_env::root(app) else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("stage.cloud.cloud_environments_need_a_local_pane_in"),
			"",
		);
		return;
	};
	discover(app, root, false);
}

/// Sets up checkout `root`'s cloud environment with omp on a fresh machine
/// (`fix`: its last build failed), first asking to send the model sign-ins
/// when they don't go by default; reports why it can't start.
pub fn discover(app: &mut Tern, root: PathBuf, fix: bool) {
	if let Some(why) = discover_unavailable(app) {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("stage.cloud.couldn_t_set_up_the_cloud_environment"),
			&why,
		);
		return;
	}
	if app.session.settings.cloud.send_sign_ins {
		start_discovery(app, root, fix);
	} else {
		ask::discover_sign_ins(app, root, fix);
	}
}

/// Starts discovery for checkout `root` (its sign-ins agreed): a machine
/// of the preferred size from the base template, the local tab untouched.
pub fn start_discovery(app: &mut Tern, root: PathBuf, fix: bool) {
	if discover_unavailable(app).is_some() {
		return;
	}
	let access = account::access(app).filter(|_| account::signed_in(app));
	let settings = app.session.settings.cloud.clone();
	let provider = match Provider::new(&settings, access) {
		Ok(provider) => provider,
		Err(error) => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.cloud.couldn_t_set_up_the_cloud_environment"),
				&error.to_string(),
			);
			return;
		},
	};
	let Some(local) = app.session.screen_client(LOCAL).cloned() else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_set_up_the_cloud_environment"),
			&tr!("stage.cloud.this_computer_s_session_daemon_isn_t"),
		);
		return;
	};
	let wake = app.desktop.cloud.wake.clone();
	let home = crate::session::home_dir();
	let order = Order {
		plan: crate::cloud::discover::plan(&root, Some(home.as_path())),
		provider,
		picked: None,
		include: Vec::new(),
		github: settings.github,
		sign_ins: true,
		git: app.session.settings.git.git_config(),
		local,
		mode: Mode::Discover { fix },
	};
	let name = order.plan.name();
	match Job::start(order, wake) {
		Ok(job) => {
			app.desktop.cloud.step = Some(describe(&name, &Step::Packing));
			app.desktop.cloud.job = Some(job);
			app.desktop.cloud.scripted = None;
			app.desktop.cloud.sending = None;
			app.desktop.cloud.ended.clear();
			app.desktop.cloud.discovery = Some(Discovery {
				root,
				project: None,
				machine: None,
				poller: None,
				pickup: Pickup::default(),
			});
		},
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!(
				"stage.cloud.couldn_t_set_up_s_cloud_environment",
				name = AsRef::<str>::as_ref(&name),
			),
			&error.to_string(),
		),
	}
	start_keepers(app);
	app.render();
}

/// A discovery's machine is the window's: its draft is read from now on.
///
/// # Errors
/// The draft can't be read: no provider or no reading thread.
fn follow(app: &mut Tern, machine: &Machine, discovered: Discovered) -> Result<(), String> {
	let poller = match provider_for(app, &machine.provider) {
		Ok(provider) => {
			Poller::start(provider.client, discovered.envd, app.desktop.cloud.wake.clone())
				.map_err(|e| e.to_string())
		},
		Err(error) => Err(error.to_string()),
	};
	if let Err(error) = &poller {
		tracing::warn!(%error, "cannot read the cloud environment draft");
	}
	let discovery = app
		.desktop
		.cloud
		.discovery
		.get_or_insert_with(|| Discovery {
			root:    discovered.root.clone(),
			project: None,
			machine: None,
			poller:  None,
			pickup:  Pickup::default(),
		});
	discovery.root = discovered.root;
	discovery.project = Some(discovered.project);
	discovery.machine = Some((machine.provider.clone(), machine.sandbox.clone()));
	discovery.poller = poller.map(Some)?;
	Ok(())
}

/// Applies the draft reads since the last poll.
fn poll_discovery(app: &mut Tern) {
	let Some(discovery) = &mut app.desktop.cloud.discovery else {
		return;
	};
	let Some(poller) = &discovery.poller else {
		return;
	};
	let nexts: Vec<Next> = poller
		.poll()
		.into_iter()
		.map(|read| discovery.pickup.saw(read.as_deref()))
		.collect();
	for next in nexts {
		match next {
			Next::Wait => {},
			Next::Notify(why) => stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.cloud.omp_s_environment_draft_isn_t_valid"),
				&why,
			),
			Next::Open(definition) => {
				let Some(discovery) = &app.desktop.cloud.discovery else {
					return;
				};
				let Some(project) = discovery.project.clone() else {
					continue;
				};
				let root = discovery.root.clone();
				super::cloud_env::open_with_draft(app, project, root, definition);
				stencil_kit::toast(
					&mut app.ui,
					&tr!("stage.cloud.draft_ready"),
					&tr!("stage.cloud.review_the_cloud_environment_then_save_to"),
				);
			},
			Next::Stop => {
				if let Some(discovery) = &mut app.desktop.cloud.discovery {
					discovery.poller = None;
				}
			},
		}
	}
}

/// The Cloud environment sheet saved a discovery's draft for `project`:
/// the draft is no longer read, and the user decides whether the machine
/// goes.
pub fn draft_saved(app: &mut Tern, project: &ProjectKey) {
	let Some(discovery) = &mut app.desktop.cloud.discovery else {
		return;
	};
	if discovery.project.as_ref() != Some(project) {
		return;
	}
	discovery.pickup.saved();
	discovery.poller = None;
	let Some((provider, sandbox)) = discovery.machine.clone() else {
		return;
	};
	let Some(name) = app
		.desktop
		.cloud
		.machines
		.iter()
		.find(|m| m.provider == provider && m.sandbox == sandbox)
		.map(|m| m.name.clone())
	else {
		app.desktop.cloud.discovery = None;
		return;
	};
	ask::discard_discovery(app, sandbox, &name);
}

/// Discard answered: the discovery's machine `sandbox` goes (killed, its
/// host and record dropped).
pub fn discard_discovery(app: &mut Tern, sandbox: &str) {
	let machine = app
		.desktop
		.cloud
		.discovery
		.take()
		.and_then(|d| d.machine)
		.filter(|(_, s)| s == sandbox)
		.and_then(|(provider, id)| {
			app.desktop
				.cloud
				.machines
				.iter()
				.find(|m| m.provider == provider && m.sandbox == id)
				.cloned()
		});
	if let Some(machine) = machine {
		discard(app, &machine);
	}
}

/// Keep answered: the discovery's machine stays as any other cloud machine.
pub fn keep_discovery(app: &mut Tern) {
	app.desktop.cloud.discovery = None;
}

/// The omp question answered: send now (`now`) or wait for the turns to end.
pub fn busy_answered(app: &mut Tern, now: bool) {
	if let Some(job) = &app.desktop.cloud.back {
		job.answer(if now { Answer::SendNow } else { Answer::Wait });
	}
	if let Some(job) = &app.desktop.cloud.job {
		job.answer(if now { Answer::SendNow } else { Answer::Wait });
	}
}

/// Ends the omp panes the send carries: a shell takes each one's place, so
/// the tab keeps its shape while the send runs.
fn end_panes(app: &mut Tern, ended: &[Ended]) {
	for end in ended {
		let Some(pane) = app.session.pane_mut(end.pane) else {
			continue;
		};
		// An agent block would start a new omp: a shell comes back instead.
		pane.agent.command = None;
		pane.agent.no_agent = false;
		app.session.restart(end.pane);
	}
}

/// Resumes here the conversations a send that stopped short ended: each
/// pane's shell is typed `omp --resume '<file>'`; a pane closed meanwhile
/// comes back as a tab of its own.
fn resume(app: &mut Tern, ended: Vec<Ended>) {
	for end in ended {
		let Some(line) = crate::cloud::resume_line(Some(""), &end.file) else {
			let why = tr!("stage.cloud.shell_quoting", file = &end.file);
			let title = tr!("stage.cloud.could_not_resume_chat");
			stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &title, &why);
			continue;
		};
		match app.session.pane_mut(end.pane).and_then(|p| p.term.as_mut()) {
			Some(term) => term.write(format!("{line}\r").as_bytes()),
			None => {
				app.session
					.new_tab_with(Launch { command: Some(line), ..Launch::default() });
			},
		}
	}
}

fn describe(name: &str, step: &Step) -> String {
	match step {
		Step::Packing => tr!("stage.cloud.packing", name = AsRef::<str>::as_ref(&name)),
		Step::Waiting => tr!("stage.cloud.waiting_for_omp_to_finish").into_owned(),
		Step::Starting => tr!("stage.cloud.starting_a_cloud_machine").into_owned(),
		Step::Booting => tr!("stage.cloud.booting_tern").into_owned(),
		Step::Connecting => tr!("stage.cloud.connecting").into_owned(),
		Step::Uploading { sent, total } => {
			tr!("stage.cloud.uploading_mb", mb_sent = mb(*sent), mb_total = mb(*total),)
		},
		Step::SettingUp(line) => tr!(
			"stage.cloud.setting_up",
			name = AsRef::<str>::as_ref(&name),
			line = AsRef::<str>::as_ref(&line),
		),
	}
}

const fn mb(bytes: u64) -> u64 {
	bytes / 1_000_000
}

fn stop_asked(app: &mut Tern) {
	if app.desktop.cloud.back.is_none()
		&& app.desktop.cloud.job.is_none()
		&& app.desktop.cloud.scripted.is_some()
	{
		stop(app);
		return;
	}
	if let Some(name) = app.desktop.cloud.back.as_ref().map(|j| j.name().to_owned()) {
		ask::stop_cloud(app, &name);
		return;
	}
	if let Some(name) = app.desktop.cloud.job.as_ref().map(|j| j.name().to_owned()) {
		ask::stop_cloud(app, &name);
	}
}

/// Starts newly authorized keepers and applies job events and keeper lists.
pub fn poll(app: &mut Tern) {
	if account::signed_in(app)
		&& app
			.desktop
			.cloud
			.machines
			.iter()
			.any(|m| m.provider == ProviderId::Stencil)
		&& !app
			.desktop
			.cloud
			.keepers
			.iter()
			.any(|lease| lease.provider == ProviderId::Stencil)
	{
		start_keepers(app);
		update_leases(app);
	}
	let mut changed = false;
	let polled = app
		.desktop
		.cloud
		.job
		.as_ref()
		.map(|job| (job.name().to_owned(), job.poll()));
	if let Some((name, events)) = polled {
		changed |= !events.is_empty();
		for event in events {
			match event {
				Event::Step(step) => app.desktop.cloud.step = Some(describe(&name, &step)),
				Event::Busy(count) => ask::cloud_busy(app, count),
				Event::End(ended) => {
					end_panes(app, &ended);
					app.desktop.cloud.ended = ended;
				},
				Event::Ready(ready) => {
					let (tab, _) = finish(app);
					adopt(app, *ready, tab);
				},
				Event::Failed(error) => {
					let (_, ended) = finish(app);
					resume(app, ended);
					let title = if forget_pending_discovery(app) {
						tr!(
							"stage.cloud.couldn_t_set_up_s_cloud_environment",
							name = AsRef::<str>::as_ref(&name),
						)
					} else {
						tr!("stage.cloud.couldn_t_send_to_cloud_2", name = AsRef::<str>::as_ref(&name))
					};
					stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &title, &error);
				},
				Event::Canceled => {
					let (_, ended) = finish(app);
					resume(app, ended);
					let title = if forget_pending_discovery(app) {
						tr!("stage.cloud.cloud_environment_setup_canceled")
					} else {
						tr!("stage.cloud.send_to_cloud_canceled")
					};
					stencil_kit::toast_level(&mut app.ui, ToastLevel::Info, &title, "");
				},
			}
		}
	}
	changed |= poll_back(app);
	poll_discovery(app);
	let lists: Vec<_> = app
		.desktop
		.cloud
		.keepers
		.iter()
		.filter_map(|lease| {
			lease
				.keeper
				.poll()
				.map(|machines| (lease.provider.clone(), machines))
		})
		.collect();
	for (provider, machines) in lists {
		let listed: BTreeSet<&str> = machines.iter().map(|m| m.sandbox_id.as_str()).collect();
		// A bring-back owns lifecycle changes until its local tab exists.
		if app.desktop.cloud.back.is_none() {
			reap(app, &provider, &listed);
		}
		changed = true;
	}
	if changed {
		app.render();
	}
}

/// Pause preferences and host connections can change without a cloud reply.
fn update_leases(app: &mut Tern) {
	for lease in &mut app.desktop.cloud.keepers {
		let connected = app
			.desktop
			.cloud
			.machines
			.iter()
			.filter(|m| m.provider == lease.provider)
			.filter(|m| {
				host_of_machine(&app.session, m).is_some_and(|h| h.link.state == HostState::Connected)
			})
			.map(|m| m.sandbox.as_str());
		if !connected
			.clone()
			.eq(lease.connected.iter().map(String::as_str))
		{
			lease.connected.clear();
			lease.connected.extend(connected.map(str::to_owned));
			lease.keeper.set_connected(lease.connected.clone());
		}
		let minutes = app.session.settings.cloud.pause_after_min;
		if lease.pause_after_min != minutes {
			lease.keeper.set_pause_after_min(minutes);
			lease.pause_after_min = minutes;
		}
	}
}

fn poll_back(app: &mut Tern) -> bool {
	use crate::cloud::back::Event as BackEvent;
	let events = app
		.desktop
		.cloud
		.back
		.as_ref()
		.map_or_default(|job| job.poll());
	let changed = !events.is_empty();
	for event in events {
		match event {
			BackEvent::Step(step) => app.desktop.cloud.step = Some(step),
			BackEvent::Busy(count) => ask::cloud_busy(app, count),
			BackEvent::End(ended) => {
				end_panes(app, &ended);
				app.desktop.cloud.ended = ended;
			},
			BackEvent::Ready(tab) => {
				app.session.switch_host(LOCAL);
				let count = app.session.tabs.len();
				app.session
					.open_sent(app.session.space, crate::session::home_dir(), &tab);
				if app.session.tabs.len() > count {
					if let Some(job) = &app.desktop.cloud.back {
						job.finish(
							app.desktop
								.cloud
								.returning
								.as_ref()
								.is_some_and(|(_, discard, _)| *discard),
						);
					}
				} else if let Some(job) = &app.desktop.cloud.back {
					job.cancel();
				}
			},
			BackEvent::Complete => {
				if let Some((id, discard, machine)) = app.desktop.cloud.returning.take() {
					if let Some(index) = app.session.tab_index(id) {
						app.session.drop_tab(index);
					}
					if discard {
						if let Some(host) = host_of_machine(&app.session, &machine).map(|h| h.id) {
							app.session.disconnect_host(host);
						}
						remove_record(app, &machine.provider, &machine.sandbox);
					}
				}
				app.desktop.cloud.back = None;
				app.desktop.cloud.ended.clear();
				app.desktop.cloud.step = None;
			},
			BackEvent::Failed(error) => {
				let ended = std::mem::take(&mut app.desktop.cloud.ended);
				resume(app, ended);
				app.desktop.cloud.back = None;
				app.desktop.cloud.returning = None;
				app.desktop.cloud.step = Some(error.clone());
				app.desktop.cloud.scripted = Some(String::from("Bring back failed"));
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					&tr!("stage.cloud.couldn_t_bring_back_from_cloud"),
					&error,
				);
			},
			BackEvent::Canceled => {
				let ended = std::mem::take(&mut app.desktop.cloud.ended);
				resume(app, ended);
				app.desktop.cloud.back = None;
				app.desktop.cloud.returning = None;
				app.desktop.cloud.step = None;
			},
		}
	}
	changed
}

/// A discovery whose job stopped short is over; whether there was one.
fn forget_pending_discovery(app: &mut Tern) -> bool {
	app.desktop
		.cloud
		.discovery
		.take_if(|discovery| discovery.machine.is_none())
		.is_some()
}

/// The send is over: the tab it carried and the omp panes it ended.
fn finish(app: &mut Tern) -> (Option<u64>, Vec<Ended>) {
	app.desktop.cloud.job = None;
	app.desktop.cloud.step = None;
	(app.desktop.cloud.sending.take(), std::mem::take(&mut app.desktop.cloud.ended))
}

fn remove_record(app: &mut Tern, provider: &ProviderId, sandbox: &str) {
	// A discovery's draft goes with its machine.
	if app.desktop.cloud.discovery.as_ref().is_some_and(|d| {
		d.machine
			.as_ref()
			.is_some_and(|(p, s)| p == provider && s == sandbox)
	}) {
		app.desktop.cloud.discovery = None;
	}
	if let Some(store) = &mut app.desktop.cloud.store
		&& let Err(error) = store.remove(provider, sandbox)
	{
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_forget_cloud_machine"),
			&error.to_string(),
		);
	}
	app.desktop
		.cloud
		.machines
		.retain(|m| &m.provider != provider || m.sandbox != sandbox);
}

fn reap(app: &mut Tern, provider: &ProviderId, listed: &BTreeSet<&str>) {
	let gone: Vec<Machine> = app
		.desktop
		.cloud
		.machines
		.iter()
		.filter(|m| &m.provider == provider && !listed.contains(m.sandbox.as_str()))
		.cloned()
		.collect();
	for machine in gone {
		if let Some(host) = host_of_machine(&app.session, &machine).map(|h| h.id) {
			app.session.disconnect_host(host);
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&tr!("stage.cloud.cloud_machine_is_gone"),
				&machine.name,
			);
		} else if !app.session.is_ephemeral()
			&& let Some(spec) = spec_of(&machine)
			&& let Err(error) = remote::remove_host(&spec)
		{
			tracing::warn!(%error, "cannot forget cloud host");
		}
		remove_record(app, &machine.provider, &machine.sandbox);
	}
}

fn spec_of(machine: &Machine) -> Option<HostSpec> {
	machine.host.parse().ok()
}

fn host_of_machine<'a>(session: &'a Session, machine: &Machine) -> Option<&'a hosts::Host> {
	let address = spec_of(machine)?.to_string();
	session.hosts().iter().find(|h| h.address() == address)
}

/// Persists and connects a ready machine, opening the sent tab there, and
/// closes local tab `sent` (the tab it came from).
pub fn adopt(app: &mut Tern, ready: Ready, sent: Option<u64>) {
	if ready.environment.is_some()
		&& matches!(ready.machine.provider, ProviderId::SelfHosted { .. })
		&& let Ok(provider) = provider_for(app, &ready.machine.provider)
	{
		ready.refresh_environment(provider);
	}
	let Ready { machine, address, cwd, tab, warning, github_sent, missing, discovered, .. } = ready;
	let name = machine.name.clone();
	let host = format!("{name} (cloud)");
	let spec = match address.parse::<HostSpec>() {
		Ok(spec) => spec,
		Err(error) => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.cloud.couldn_t_connect_to", host = AsRef::<str>::as_ref(&host)),
				&error.to_string(),
			);
			return;
		},
	};
	if app.desktop.cloud.store.is_none() {
		match Store::load() {
			Ok(store) => app.desktop.cloud.store = Some(store),
			Err(error) => stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.cloud.couldn_t_load_cloud_machines"),
				&error.to_string(),
			),
		}
	}
	if let Some(store) = &mut app.desktop.cloud.store
		&& let Err(error) = store.upsert(machine.clone())
	{
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_save_cloud_machine"),
			&error.to_string(),
		);
	}
	if !app.session.is_ephemeral() {
		if let Err(error) = remote::add_host(&spec) {
			tracing::warn!(%error, "cannot save cloud host");
		}
		if let Err(error) = remote::rename_host(&spec, Some(host.as_str())) {
			tracing::warn!(%error, "cannot save cloud host name");
		}
	}
	match app.session.add_host(&spec.to_string()) {
		Ok(id) => {
			app.session.open_fresh_at(id, Start {
				name: name.clone(),
				cwd:  PathBuf::from(cwd),
				tab:  Some(tab),
			});
			// The tab lives on the machine now.
			if let Some(index) = sent.and_then(|t| app.session.tab_index(t)) {
				app.session.drop_tab(index);
			}
		},
		Err(error) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_connect_to", host = AsRef::<str>::as_ref(&host)),
			&error,
		),
	}
	app.desktop
		.cloud
		.machines
		.retain(|m| m.provider != machine.provider || m.sandbox != machine.sandbox);
	let followed = discovered.map(|discovered| follow(app, &machine, discovered));
	app.desktop.cloud.machines.push(machine);
	start_keepers(app);
	for lease in &app.desktop.cloud.keepers {
		lease.keeper.refresh();
	}
	match (followed, missing) {
		(Some(Ok(())), _) => stencil_kit::toast(
			&mut app.ui,
			&tr!("stage.cloud.omp_is_setting_up_in_the_cloud", name = AsRef::<str>::as_ref(&name)),
			&tr!("stage.cloud.its_draft_environment_opens_here_when_it"),
		),
		(Some(Err(error)), _) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!(
				"stage.cloud.couldn_t_follow_s_environment_draft",
				name = AsRef::<str>::as_ref(&name),
			),
			&error,
		),
		(None, Some(root)) => notice_missing(app, &name, &root),
		(None, None) => stencil_kit::toast(
			&mut app.ui,
			&tr!("stage.cloud.sent_to_cloud", name = AsRef::<str>::as_ref(&name)),
			&tr!("stage.cloud.pauses_after_the_configured_idle_timeout"),
		),
	}
	if let Some(warning) = warning {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.sent_with_a_problem", name = AsRef::<str>::as_ref(&name)),
			&warning,
		);
	}
	if app.session.settings.cloud.github && !github_sent {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("stage.cloud.no_github_sign_in_to_send"),
			&tr!("stage.cloud.run_gh_auth_login_on_the_machine"),
		);
	}
	app.render();
}

/// The notice after a Send found no environment for `root`'s project: Set
/// up starts a discovery for it.
fn notice_missing(app: &mut Tern, name: &str, root: &Path) {
	let root = root.to_owned();
	stencil_kit::toast_action(
		&mut app.ui,
		ToastLevel::Success,
		&tr!("stage.cloud.sent_to_cloud", name = AsRef::<str>::as_ref(&name)),
		&tr!("stage.cloud.environment_missing", project = crate::cloud::project_name(&root)),
		&tr!("stage.cloud.set_up"),
		"",
		move |doc| {
			let root = root.clone();
			crate::view::defer(doc, move |app| discover(app, root, false));
		},
	);
}

/// The saved machine behind a window host.
pub fn machine_of(app: &Tern, host: HostId) -> Option<&Machine> {
	let address = app.session.host(host)?.address();
	app.desktop
		.cloud
		.machines
		.iter()
		.find(|m| spec_of(m).is_some_and(|s| s.to_string() == address))
}

/// Discard confirmed: kills the sandbox, removes its record and disconnects its
/// host.
pub fn discarded(app: &mut Tern, host: HostId, sandbox: &str) {
	let Some(machine) = machine_of(app, host)
		.filter(|m| m.sandbox == sandbox)
		.cloned()
	else {
		return;
	};
	discard(app, &machine);
}

/// Kills `machine`'s sandbox, removes its record and disconnects its host
/// (or forgets the saved one when it isn't connected).
fn discard(app: &mut Tern, machine: &Machine) {
	start_keepers(app);
	let Some(lease) = app
		.desktop
		.cloud
		.keepers
		.iter()
		.find(|lease| lease.provider == machine.provider)
	else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.cloud.couldn_t_discard_machine"),
			&tr!("stage.cloud.check_your_cloud_credentials_in_settings_hosts"),
		);
		return;
	};
	lease.keeper.discard(&machine.sandbox);
	let host = host_of_machine(&app.session, machine).map(|h| h.id);
	remove_record(app, &machine.provider, &machine.sandbox);
	match host {
		Some(host) => app.session.disconnect_host(host),
		None => {
			if !app.session.is_ephemeral()
				&& let Some(spec) = spec_of(machine)
				&& let Err(error) = remote::remove_host(&spec)
			{
				tracing::warn!(%error, "cannot forget cloud host");
			}
		},
	}
	stencil_kit::toast(&mut app.ui, &tr!("stage.cloud.discarding_cloud_machine"), "");
	app.render();
}

/// Cancels the current send; the job kills any sandbox it already created.
pub fn stop(app: &mut Tern) {
	if let Some(job) = &app.desktop.cloud.back {
		job.cancel();
	}
	if app.desktop.cloud.back.is_none() && app.desktop.cloud.job.is_none() {
		app.desktop.cloud.scripted = None;
		app.desktop.cloud.step = None;
		app.render();
	}
	if let Some(job) = &app.desktop.cloud.job {
		job.cancel();
	}
}

impl View {
	fn transfer(&self) -> Option<&str> {
		self
			.back
			.as_ref()
			.map(|job| job.name())
			.or_else(|| self.job.as_ref().map(|job| job.name()))
			.or(self.scripted.as_deref())
	}
}

impl Reaction for View {
	type Props = ();

	const PHASE: Phase = Phase::Effects;

	fn react(app: &mut Tern, _: NodeId, (): &(), _: Change) {
		update_leases(app);
		let running = app.desktop.cloud.transfer().is_some() && !account::is_shown(app);
		app.ui.toggle_class(app.ui.root(), "tn-cloud", running);
	}
}

/// Cloud transfer pill inputs provided on the document root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CloudPillState {
	pub running: bool,
	pub title:   String,
	pub step:    String,
}

/// Snapshot of the cloud transfer pill inputs for [`ProgressPill`].
pub(super) fn pill_snapshot(app: &Tern) -> CloudPillState {
	let cloud = &app.desktop.cloud;
	let transfer = cloud.transfer();
	let running = transfer.is_some() && !account::is_shown(app);
	let title =
		transfer.map_or_default(|name| tr!("stage.cloud.cloud_transfer_click_to_stop", n = name));
	CloudPillState { running, title, step: cloud.step.clone().unwrap_or_default() }
}

struct ProgressPill;

impl RetainedComponent for ProgressPill {
	type Action = Infallible;
	type Props<'a> = ();
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-cloud", &CLOUD));

	fn mount(_doc: &mut Document, pill: NodeId, (): ()) -> (NodeId, ()) {
		(pill, ())
	}

	fn patch(_doc: &mut Document, _pill: NodeId, _state: &mut (), (): ()) {}

	fn render(doc: &mut Document, pill: NodeId, _state: &mut ()) {
		let Some(state) = doc.use_context::<CloudPillState>(pill).cloned() else {
			return;
		};
		super::update::arrive(doc, pill, state.running);
		if !state.running && !doc.children(pill).is_empty() {
			return;
		}
		ui!(patch doc, pill =>
			<button class="tn-kick" aria-label={tr!("stage.cloud.sending_to_cloud")} title={state.title}
				on:click={|doc, _| crate::view::defer(doc, stop_asked)}>
				<span class="tn-kick-fx" aria-hidden="true"/>
				<i:rocket/><span class="lbl">{state.step}</span>
			</button>
		);
	}
}

const SCRIPT_NAME: &str = "stencil";

/// Offline cloud progress-pill scenarios.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Packs a checkout.
	#[op("cloud packing")]
	Packing,
	/// Starts a machine.
	#[op("cloud starting")]
	Starting,
	/// Boots Tern.
	#[op("cloud booting")]
	Booting,
	/// Connects the daemon.
	#[op("cloud connecting")]
	Connecting,
	/// Waits for omp to finish its turn.
	#[op("cloud waiting")]
	Waiting,
	/// Uploads megabytes sent out of total.
	#[op("cloud uploading {sent} {total}")]
	Uploading {
		/// Megabytes sent.
		sent:  u64,
		/// Total megabytes.
		total: u64,
	},
	/// Applies the checkout with the latest output line.
	#[op("cloud setting-up {line}")]
	SettingUp(String),
	/// Ends the job.
	#[op("cloud off")]
	Off,
}

impl Script {
	fn step(&self) -> Option<Step> {
		let bytes = |mb: u64| mb.saturating_mul(1_000_000);
		Some(match self {
			Self::Packing => Step::Packing,
			Self::Starting => Step::Starting,
			Self::Booting => Step::Booting,
			Self::Connecting => Step::Connecting,
			Self::Waiting => Step::Waiting,
			Self::Uploading { sent, total } => {
				Step::Uploading { sent: bytes(*sent), total: bytes(*total) }
			},
			Self::SettingUp(line) => Step::SettingUp(line.clone()),
			Self::Off => return None,
		})
	}

	/// Applies the offline step and settles the pill.
	///
	/// # Errors
	/// Every step succeeds.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let step = self.step();
		app.desktop.cloud.scripted = step.as_ref().map(|_| String::from(SCRIPT_NAME));
		app.desktop.cloud.step = step.map(|step| describe(SCRIPT_NAME, &step));
		app.render();
		Ok(Settle::After(450.0))
	}
}

#[cfg(test)]
mod tests {
	use stencil_platform::DialogResult;
	use stencil_window::system::answer_dialog;

	use super::*;
	use crate::{settings::Settings, view::hosts::disconnect};

	/// A machine whose host is `endpoint`.
	fn machine_at(endpoint: &str) -> Machine {
		Machine {
			provider:  ProviderId::Stencil,
			sandbox:   String::from("mch_1"),
			host:      endpoint.to_owned(),
			name:      String::from("repo"),
			checkouts: vec![crate::cloud::machines::SentCheckout {
				root: PathBuf::from("/w/repo"),
				dir:  String::from("~/repo"),
				sent: crate::cloud::machines::Sent {
					branch:   None,
					head:     String::from("a"),
					index:    String::from("b"),
					worktree: String::from("c"),
				},
			}],
			tab:       crate::cloud::machines::SentTab {
				name:   None,
				color:  None,
				layout: crate::cloud::tab::Layout::Pane(0),
				focus:  0,
				panes:  Vec::new(),
			},
		}
	}

	/// Disconnecting from a cloud machine's host asks to discard the machine;
	/// Cancel keeps the host in the window and the machine.
	#[test]
	fn canceling_the_discard_keeps_the_cloud_host_and_its_machine() {
		let endpoint = stencil_net::NodeId::from_seed(&[0x66; 32]).to_string();
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let host = app.session.stage_host(&endpoint).expect("a host");
		let machine = machine_at(&endpoint);
		app.desktop.cloud.machines.push(machine.clone());

		disconnect(&mut app, host);
		let [question] = app.system.dialogs().collect::<Vec<_>>()[..] else {
			panic!("disconnecting asks first");
		};
		assert!(app.session.host(host).is_some(), "it stays while the question is open");
		answer_dialog(&mut app, question, DialogResult::Message { button: 1, checked: false });
		assert_eq!(app.system.dialogs().count(), 0, "answered");
		assert!(app.session.host(host).is_some(), "Cancel keeps it in the window");
		assert_eq!(app.desktop.cloud.machines, [machine], "Cancel discards nothing");
	}
	#[test]
	fn scenario_steps_parse_and_print_back() {
		for line in
			["cloud packing", "cloud waiting", "cloud booting", "cloud uploading 12 48", "cloud off"]
		{
			assert_eq!(line.parse::<Script>().map(|s| s.to_string()).as_deref(), Ok(line));
		}
		assert!("cloud uploading 12".parse::<Script>().is_err());
	}
	#[test]
	fn steps_read_as_the_pill_says_them() {
		assert_eq!(describe("repo", &Step::Packing), "Packing repo…");
		assert_eq!(describe("repo", &Step::Waiting), "Waiting for omp to finish…");
		assert_eq!(describe("repo", &Step::Starting), "Starting a cloud machine…");
		assert_eq!(describe("repo", &Step::Booting), "Booting Tern…");
		assert_eq!(describe("repo", &Step::Connecting), "Connecting…");
		assert_eq!(
			describe("repo", &Step::Uploading { sent: 2_500_000, total: 10_000_000 }),
			"Uploading 2/10 MB…"
		);
		assert_eq!(
			describe("repo", &Step::SettingUp(String::from("Cloning"))),
			"Setting up repo · Cloning"
		);
	}
	#[test]
	fn machines_are_matched_to_hosts_by_endpoint() {
		let endpoint = stencil_net::NodeId::from_seed(&[0x66; 32]).to_string();
		let machine = machine_at(&endpoint);
		assert_eq!(
			spec_of(&machine).unwrap().to_string(),
			endpoint.parse::<HostSpec>().unwrap().to_string()
		);
		assert!(spec_of(&Machine { host: String::new(), ..machine }).is_none());
	}
}
