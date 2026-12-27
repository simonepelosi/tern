//! Hosts: whether this machine's sessions may be shared
//! ([`crate::settings::Settings::share_sessions`]), which machine remote
//! panes' browser blocks reach at `localhost`
//! ([`crate::settings::Settings::remote_localhost`]), this Mac and the remote
//! hosts whose sessions join the window (connection, who acts there, rename /
//! trust / retry / disconnect, and Update for one running an older Tern:
//! [`crate::view::hosts::update`]), saved hosts not connected now (rename /
//! connect / forget), each remote host's notices (quiet or not) and whether
//! this machine shares it with the devices that connect here, the hosts
//! other hosts' machines share (connect), the host keys Tern pinned (trust
//! on first use,
//! `stencil_net::pins::KnownHosts`), each forgettable, and Send to cloud's
//! preferences ([`crate::settings::cloud`]; the self-hosted API key goes to
//! the secret store, never `settings.json`).

#[cfg(native)]
use std::path::PathBuf;

use stencil_kit::prefs::{self as kit, actions, section};
#[cfg(cloud)]
use stencil_kit::prefs::{Steps, row, stepper, text};
#[cfg(native)]
use stencil_kit::prefs::{segmented, switch};
use stencil_ui::{Document, NodeId, Tag, ui};
#[cfg(cloud)]
use stencil_ui::{Event, Key};
use tern_icons::Icon;

use super::{HostSnapshot, TernPrefsModel};
#[cfg(desktop)]
use crate::settings::cloud::{CloudSettings, SelfHosted};
#[cfg(desktop)]
use crate::view::Tern;
#[cfg(native)]
use crate::{session::hosts::HostId, settings::RemoteLocalhost};
use crate::{
	session::hosts::HostState,
	view::{commands::Command, hosts::set_dot},
};

/// Send to cloud's settings without what changes as its fields are typed
/// (the URLs, template and globs), keeping what restructures the page:
/// the provider, and whether a URL is plain `http://` (the warning).
#[cfg(desktop)]
pub(super) fn discrete(cloud: &CloudSettings) -> CloudSettings {
	let insecure = cloud.self_hosted.insecure();
	CloudSettings {
		self_hosted: SelfHosted {
			domain:      String::new(),
			api_url:     if insecure {
				"http://".into()
			} else {
				String::new()
			},
			sandbox_url: String::new(),
			template:    String::new(),
		},
		include: Vec::new(),
		..cloud.clone()
	}
}

/// Builds the page.
pub fn build(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	// Only a desktop serves its sessions: a browser tab and iOS are clients.
	#[cfg(desktop)]
	{
		let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.hosts.sharing"));
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.hosts.share_sessions"),
			&stencil_i18n::tr!(
				"prefs.hosts.share_sessions_remote",
				machine = &crate::session::hosts::this_machine()
			),
			|s| s.share_sessions,
			|s, v| s.share_sessions = v,
		);
	}
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.hosts.connected"));
	let list = doc.create(Tag::Div);
	doc.append(sec, list);
	ui!(patch doc, list => <div class="pf-list tn-ph-list"/>);
	for row in model.hosts.iter() {
		host(
			doc,
			#[cfg(native)]
			prefs,
			#[cfg(native)]
			model,
			list,
			row,
		);
	}
	#[cfg(native)]
	saved(doc, prefs, model, list);
	#[cfg(native)]
	{
		shared(doc, prefs, model);
		let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.hosts.browser_blocks"));
		let this_machine = crate::session::hosts::this_machine_label();
		segmented(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.hosts.remote_panes_reach_localhost_on"),
			&stencil_i18n::tr!("prefs.hosts.which_machine_answers_localhost"),
			&[
				(RemoteLocalhost::Host, &stencil_i18n::tr!("prefs.hosts.remote_host")),
				(RemoteLocalhost::ThisMachine, &this_machine),
			],
			|s| s.remote_localhost,
			|s, v| s.remote_localhost = v,
		);
		let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.hosts.notices"));
		switch(
			doc,
			prefs,
			model,
			sec,
			&stencil_i18n::tr!("prefs.hosts.connection_notices"),
			&stencil_i18n::tr!("prefs.hosts.say_when_a_remote_host_can_t"),
			|s| s.host_notices,
			|s, v| s.host_notices = v,
		);
	}
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!("prefs.hosts.add_a_host"),
		&stencil_i18n::tr!("prefs.hosts.set_it_up_with_tern_remote_install"),
	);
	let add_btn = doc.create(Tag::Button);
	doc.append(ctl, add_btn);
	ui!(patch doc, add_btn =>
		<button class="btn sm" title={Command::AddRemoteHost.title()}
			on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| Command::AddRemoteHost.run(app))}><i:plus/>{stencil_i18n::tr!("prefs.hosts.add_remote_host")}</button>
	);
	#[cfg(native)]
	known(doc, prefs, model);
	#[cfg(cloud)]
	cloud(doc, prefs, model);
}

/// Marks host row `ph` `below` while its buttons `acts` do not fit beside
/// `who`, its name and status: the stylesheet shows the icon buttons there
/// without a hover, which would leave their line blank. A `@container` query
/// cannot tell: where a row wraps depends on its button's label and the font,
/// not on the row's width alone.
fn mark_below(doc: &mut Document, ph: NodeId, who: NodeId, acts: NodeId) {
	doc.observe_size(ph, move |doc, ph, _| {
		let below = doc.rect_now(acts).raw().y >= doc.rect_now(who).raw().bottom();
		doc.toggle_class(ph, "below", below);
	});
}

/// One connected (or connecting) host's row.
fn host(
	doc: &mut Document,
	#[cfg(native)] prefs: kit::Prefs,
	#[cfg(native)] model: &TernPrefsModel,
	list: NodeId,
	row: &HostSnapshot,
) {
	let HostSnapshot { ref name, ref address, ref state, ref identity, local, .. } = *row;
	let where_ = if local {
		crate::session::hosts::this_machine_label().into_owned()
	} else {
		address.clone()
	};
	let mut dot = NodeId::default();
	let mut who = NodeId::default();
	let mut sub = NodeId::default();
	let mut acts = NodeId::default();
	let ph = doc.create(Tag::Div);
	doc.append(list, ph);
	ui!(patch doc, ph =>
		<div class="tn-ph">
			<span ref={&mut dot}/>
			<div ref={&mut who} class="tn-ph-who">
				<div class="t"><span class="nm">{name.clone()}</span><span class="dim">{where_}</span></div>
				<div ref={&mut sub} class="s"/>
			</div>
			<div ref={&mut acts} class="tn-ph-acts acts"/>
		</div>
	);
	mark_below(doc, ph, who, acts);
	set_dot(doc, dot, state);
	let line = match (state, identity) {
		(HostState::Connected, Some(chain)) => chain.clone(),
		(state, _) => state.describe(),
	};
	#[cfg(desktop)]
	let (line, upgrade) = {
		use crate::view::hosts::update;
		let upgrade = row.update_offered;
		match (&row.update_status, &row.service) {
			(Some(status), _) => (update::describe(status), upgrade),
			(None, Some(service)) if upgrade.is_some() => (
				stencil_i18n::tr!(
					"prefs.hosts.runs_version",
					line = line.as_str(),
					service = service.describe(),
					machine = crate::session::hosts::this_machine().as_ref(),
					current = crate::this_build(),
				),
				upgrade,
			),
			_ => (line, upgrade),
		}
	};
	doc.set_text(sub, &line);
	doc.set_attr(sub, "title", line);
	// A browser tab has no remote hosts: its one host is the page's.
	#[cfg(native)]
	if !local {
		let icons = icon_group(doc, acts);
		toggles(doc, prefs, model, icons, address, name);
		remote_actions(doc, icons, row.id, name);
	}
	#[cfg(desktop)]
	if let Some(upgrade) = upgrade {
		let id = row.id;
		let title = match upgrade.command() {
			None => stencil_i18n::tr!(
				"prefs.hosts.install_the_newest_tern_on_name_its",
				name = stencil_i18n::Arg::display(&name)
			),
			Some(command) => stencil_i18n::tr!(
				"prefs.hosts.run_command_on_host",
				command = command,
				name = name.as_str(),
			),
		};
		doc.add_class(ph, "labeled");
		let btn = doc.create(Tag::Button);
		doc.append(acts, btn);
		ui!(patch doc, btn =>
			<button class="btn sm" title={title}
				on:click={move |doc: &mut Document, _| crate::view::defer(doc, move |app| crate::view::hosts::update::start(app, id))}><i:download/>{stencil_i18n::tr!("prefs.hosts.update")}</button>
		);
	}
	#[cfg(native)]
	if !local {
		attention(doc, ph, acts, row.id, state);
	}
}

/// Remote host `address`'s (shown as `name`) notice and sharing toggles:
/// a bell that quiets its notices (a moon while quiet) and, where this
/// machine serves its sessions, whether the devices that connect here are
/// offered it (people while shared, a lock while private).
#[cfg(native)]
fn toggles(
	doc: &mut Document,
	prefs: kit::Prefs,
	model: &TernPrefsModel,
	icons: NodeId,
	address: &str,
	name: &str,
) {
	let quiet = model.host_quiet(address);
	// The names stay the same in both positions: `aria-pressed` tells them
	// apart.
	let label = stencil_i18n::tr!(
		"prefs.hosts.quiet_notices_for_name",
		name = stencil_i18n::Arg::display(&(name))
	);
	let title = if quiet {
		stencil_i18n::tr!(
			"prefs.hosts.name_s_notices_are_quiet_its_status",
			name = stencil_i18n::Arg::display(&(name))
		)
	} else {
		stencil_i18n::tr!(
			"prefs.hosts.quiet_name_s_notices_no_notice_when",
			name = stencil_i18n::Arg::display(&(name))
		)
	};
	let target = address.to_owned();
	let r = doc.create(Tag::Button);
	doc.append(icons, r);
	ui!(patch doc, r =>
		<button class="icon-btn" aria-pressed={quiet.to_string()} aria-label={label} title={title}
			on:click={move |doc, _| {
				super::with_model(doc, prefs, |m| m.set_host_quiet(&target, !quiet));
				let target = target.clone();
				crate::view::defer(doc, move |app| {
					app.session.set_host_quiet(&target, !quiet);
					super::refresh(app);
					app.render();
				});
			}}>
			if quiet { <i:moon/> } else { <i:bell/> }
		</button>
	);
	// Only a desktop serves its sessions: a phone is a client.
	#[cfg(hosts)]
	{
		let private = model.host_private(address);
		let label = stencil_i18n::tr!(
			"prefs.hosts.keep_name_local",
			name = name,
			machine = &crate::session::hosts::this_machine()
		);
		let title = if private {
			stencil_i18n::tr!(
				"prefs.hosts.local_name_hint",
				name = name,
				machine = &crate::session::hosts::this_machine()
			)
		} else {
			stencil_i18n::tr!(
				"prefs.hosts.phones_and_computers_that_connect_here_are",
				name = stencil_i18n::Arg::display(&name)
			)
		};
		let target = address.to_owned();
		let r = doc.create(Tag::Button);
		doc.append(icons, r);
		ui!(patch doc, r =>
			<button class="icon-btn" aria-pressed={private.to_string()} aria-label={label} title={title}
				on:click={move |doc, _| {
					super::with_model(doc, prefs, |m| m.set_host_private(&target, !private));
					let target = target.clone();
					crate::view::defer(doc, move |app| {
						app.session.set_host_private(&target, !private);
						super::refresh(app);
						app.render();
					});
				}}>
				if private { <i:lock/> } else { <i:users/> }
			</button>
		);
	}
}

/// The hosts the machines of the remote hosts in the window saved and
/// share, not saved here ([`crate::session::Session::shared_hosts`]), each
/// with Connect; nothing when there are none.
#[cfg(native)]
fn shared(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	if model.shared_hosts.is_empty() {
		return;
	}
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.hosts.from_your_hosts"));
	let list = doc.create(Tag::Div);
	doc.append(sec, list);
	ui!(patch doc, list => <div class="pf-list tn-ph-list"/>);
	for offer in &model.shared_hosts {
		let from = model
			.hosts
			.iter()
			.find(|h| h.id == offer.from)
			.map_or_default(|h| h.name.as_str());
		let mut acts = NodeId::default();
		let ph = doc.create(Tag::Div);
		doc.append(list, ph);
		ui!(patch doc, ph =>
			<div class="tn-ph off labeled">
				<span class="tn-hdot" aria-hidden="true"/>
				<div class="tn-ph-who">
					<div class="t"><span class="nm">{offer.name.clone()}</span><span class="dim">{offer.address.clone()}</span></div>
					<div class="s">{stencil_i18n::tr!("prefs.hosts.saved_on_from", from = stencil_i18n::Arg::display(&(from)))}</div>
				</div>
				<div ref={&mut acts} class="tn-ph-acts acts"/>
			</div>
		);
		let offer = offer.clone();
		let btn = doc.create(Tag::Button);
		doc.append(acts, btn);
		ui!(patch doc, btn =>
			<button class="btn sm" on:click={move |doc: &mut Document, _| {
				let offer = offer.clone();
				crate::view::defer(doc, move |app| {
					if let Err(error) = app.session.add_shared_host(&offer) {
						stencil_kit::toast_level(&mut app.ui, stencil_kit::ToastLevel::Error, &stencil_i18n::tr!("prefs.hosts.could_not_connect"), &error);
					}
					super::refresh(app);
					app.render();
				});
			}}><i:server/>{stencil_i18n::tr!("prefs.hosts.connect")}</button>
		);
	}
}

/// A remote host's Trust key or Retry button in `acts`, its row `ph` marked
/// `labeled` for it.
#[cfg(native)]
fn attention(doc: &mut Document, ph: NodeId, acts: NodeId, id: HostId, state: &HostState) {
	match state {
		HostState::Verify(_) => {
			doc.add_class(ph, "labeled");
			let btn = doc.create(Tag::Button);
			doc.append(acts, btn);
			ui!(patch doc, btn =>
				<button class="btn sm" on:click={move |doc: &mut Document, _| crate::view::defer(doc, move |app| { app.session.trust_host(id); app.render(); })}><i:key/>{stencil_i18n::tr!("prefs.hosts.trust_key")}</button>
			);
		},
		HostState::Failed(_) => {
			doc.add_class(ph, "labeled");
			let btn = doc.create(Tag::Button);
			doc.append(acts, btn);
			ui!(patch doc, btn =>
				<button class="btn sm" on:click={move |doc: &mut Document, _| crate::view::defer(doc, move |app| { app.session.retry_host(id); app.render(); })}><i:rewind/>{stencil_i18n::tr!("prefs.hosts.retry")}</button>
			);
		},
		_ => {},
	}
}

/// The icon buttons' group in a host row's `acts`, before its labeled button,
/// which ends the row: they share a line, beside it or above it, in the order
/// Tab goes.
#[cfg(native)]
fn icon_group(doc: &mut Document, acts: NodeId) -> NodeId {
	let icons = doc.create(Tag::Div);
	doc.append(acts, icons);
	ui!(patch doc, icons => <div class="tn-ph-icons"/>);
	icons
}

/// A remote host's Rename and Disconnect buttons, in `icons`.
#[cfg(native)]
fn remote_actions(doc: &mut Document, icons: NodeId, id: HostId, name: &str) {
	let (label, icon_title) = (
		stencil_i18n::tr!("prefs.hosts.disconnect_name", name = stencil_i18n::Arg::display(&(name))),
		stencil_i18n::tr!(
			"prefs.hosts.disconnect_name_and_forget_it",
			name = stencil_i18n::Arg::display(&(name))
		),
	);
	let current = name.to_owned();
	let rename_btn = doc.create(Tag::Button);
	doc.append(icons, rename_btn);
	ui!(patch doc, rename_btn =>
		<button class="icon-btn" aria-label={stencil_i18n::tr!("prefs.hosts.rename_name", name = stencil_i18n::Arg::display(&(name)))} title={RENAME_TITLE}
			on:click={move |doc: &mut Document, ev| {
				let anchor = ev.current;
				let current = current.clone();
				crate::view::defer(doc, move |app| crate::view::menus::rename_host(app, anchor, id, &current));
			}}><i:pen/></button>
	);
	let disc_btn = doc.create(Tag::Button);
	doc.append(icons, disc_btn);
	ui!(patch doc, disc_btn =>
		<button class="icon-btn" aria-label={label} title={icon_title}
			on:click={move |doc: &mut Document, _| crate::view::defer(doc, move |app| crate::view::hosts::disconnect(app, id))}><i:x/></button>
	);
}

/// The rename buttons' tooltip.
#[cfg(native)]
const RENAME_TITLE: &str = "Rename: only what Tern shows; no reconnect, the key stays trusted";

/// Hosts saved for relaunch but not in the window now (reconnecting at
/// launch is off, or they were never reached), each with Rename, Connect and
/// Forget (which asks first: `crate::view::hosts::forget_saved`).
#[cfg(native)]
fn saved(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel, list: NodeId) {
	if model.ephemeral {
		return;
	}
	let shown: Vec<&str> = model.hosts.iter().map(|h| h.address.as_str()).collect();
	for crate::daemon::remote::SavedHost { spec, name } in crate::daemon::remote::hosts() {
		let address = spec.to_string();
		let name = name.unwrap_or_else(|| spec.name());
		if shown.contains(&address.as_str()) {
			continue;
		}
		let mut who = NodeId::default();
		let mut acts = NodeId::default();
		let ph = doc.create(Tag::Div);
		doc.append(list, ph);
		ui!(patch doc, ph =>
			<div class="tn-ph off labeled">
				<span class="tn-hdot" aria-hidden="true"/>
				<div ref={&mut who} class="tn-ph-who">
					<div class="t"><span class="nm">{name.clone()}</span><span class="dim">{address.clone()}</span></div>
					<div class="s">{stencil_i18n::tr!("prefs.hosts.saved_not_connected")}</div>
				</div>
				<div ref={&mut acts} class="tn-ph-acts acts"/>
			</div>
		);
		mark_below(doc, ph, who, acts);
		let current = name.clone();
		let label =
			stencil_i18n::tr!("prefs.hosts.rename_name", name = stencil_i18n::Arg::display(&(name)));
		let forget =
			stencil_i18n::tr!("prefs.hosts.forget_name", name = stencil_i18n::Arg::display(&(name)));
		let forget_title = stencil_i18n::tr!(
			"prefs.hosts.forget_it_leaves_your_saved_hosts_and",
			forget = stencil_i18n::Arg::display(&(forget))
		);
		let (gone, gone_name) = (spec.clone(), name.clone());
		let target = spec;
		let icons = icon_group(doc, acts);
		toggles(doc, prefs, model, icons, &address, &name);
		let rename_btn = doc.create(Tag::Button);
		doc.append(icons, rename_btn);
		ui!(patch doc, rename_btn =>
			<button class="icon-btn" aria-label={label} title={RENAME_TITLE}
				on:click={move |doc: &mut Document, ev| {
					let anchor = ev.current;
					let target = target.clone();
					let current = current.clone();
					crate::view::defer(doc, move |app| crate::view::menus::rename_saved_host(app, anchor, target, &current));
				}}><i:pen/></button>
		);
		let forget_btn = doc.create(Tag::Button);
		doc.append(icons, forget_btn);
		ui!(patch doc, forget_btn =>
			<button class="icon-btn" aria-label={forget} title={forget_title}
				on:click={move |doc: &mut Document, _| {
					let (gone, gone_name) = (gone.clone(), gone_name.clone());
					crate::view::defer(doc, move |app| crate::view::hosts::forget_saved(app, &gone, &gone_name));
				}}><i:trash/></button>
		);
		let to = address.clone();
		let conn_btn = doc.create(Tag::Button);
		doc.append(acts, conn_btn);
		ui!(patch doc, conn_btn =>
			<button class="btn sm" on:click={move |doc: &mut Document, _| {
				let address = to.clone();
				crate::view::defer(doc, move |app| crate::view::hosts::connect_saved(app, &address));
			}}><i:server/>{stencil_i18n::tr!("prefs.hosts.connect")}</button>
		);
	}
}

/// Where the pinned keys are read: the automation's fixture, else Tern's
/// `known_hosts` (none for headless runs).
#[cfg(native)]
fn known_path(model: &TernPrefsModel) -> Option<PathBuf> {
	model.known.clone().or_else(|| {
		(!model.ephemeral)
			.then(crate::daemon::remote::known_hosts_path)
			.flatten()
	})
}

/// Send to cloud: who runs the machine (and, self-hosted, where and with
/// which key), its size, when it pauses, which sign-ins and ignored files
/// travel, and when self-hosted environments rebuild.
#[cfg(cloud)]
fn cloud(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel) {
	use crate::settings::cloud::{MachineSize, PAUSE_MAX, PAUSE_MIN, Provider};
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.hosts.cloud"));
	let labels = Provider::ALL.map(Provider::localized_label);
	let providers = std::array::from_fn::<_, { Provider::ALL.len() }, _>(|i| {
		(Provider::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.provider"),
		&stencil_i18n::tr!("prefs.hosts.who_runs_the_machines_send_to_cloud"),
		&providers,
		|s| s.cloud.provider,
		|s, v| s.cloud.provider = v,
	);
	if model.settings.cloud.provider == Provider::SelfHosted {
		self_hosted(doc, prefs, model, sec);
	}
	let labels = MachineSize::ALL.map(MachineSize::localized_label);
	let sizes = std::array::from_fn::<_, { MachineSize::ALL.len() }, _>(|i| {
		(MachineSize::ALL[i], labels[i].as_ref())
	});
	segmented(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.machine_size"),
		&stencil_i18n::tr!("prefs.hosts.what_send_to_cloud_asks_for"),
		&sizes,
		|s| s.cloud.size,
		|s, v| s.cloud.size = v,
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.pause_after"),
		&stencil_i18n::tr!("prefs.hosts.an_idle_machine_pauses_after_this_long"),
		|s| i64::from(s.cloud.pause_after_min),
		|s, v| s.cloud.pause_after_min = u32::try_from(v).unwrap_or(PAUSE_MIN),
		Steps::new(i64::from(PAUSE_MIN), i64::from(PAUSE_MAX), 5)
			.unit(stencil_i18n::tr!("prefs.units.min")),
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.send_my_model_sign_ins"),
		&stencil_i18n::tr!("prefs.hosts.so_agents_on_the_machine_use_your"),
		|s| s.cloud.send_sign_ins,
		|s, v| s.cloud.send_sign_ins = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.send_github_sign_in"),
		&stencil_i18n::tr!("prefs.hosts.your_gh_else_git_credential_token_so"),
		|s| s.cloud.github,
		|s, v| s.cloud.github = v,
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.also_send_ignored_files"),
		&stencil_i18n::tr!("prefs.hosts.git_ignored_files_matching_these_globs_travel"),
		&stencil_i18n::tr!("prefs.hosts.env_env"),
		|s| s.cloud.include.join(" "),
		|s, v| s.cloud.include = v.split_whitespace().map(str::to_owned).collect(),
	);
	stepper(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.rebuild_environments_after"),
		&stencil_i18n::tr!("prefs.hosts.self_hosted_environment_snapshots_older_than_this"),
		|s| i64::from(s.cloud.rebuild_after_days),
		|s, v| s.cloud.rebuild_after_days = u32::try_from(v).unwrap_or(1),
		Steps::new(1, 90, 1).unit(stencil_i18n::tr!("prefs.units.days")),
	);
}

/// A self-hosted E2B API's rows: where it is, its key (in the secret
/// store), the machine template, and a warning when a URL is plain HTTP.
#[cfg(cloud)]
fn self_hosted(doc: &mut Document, prefs: kit::Prefs, model: &mut TernPrefsModel, sec: NodeId) {
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.domain"),
		&stencil_i18n::tr!("prefs.hosts.your_e2b_domain_the_api_at_api"),
		"e2b.example.com",
		|s| s.cloud.self_hosted.domain.clone(),
		|s, v| v.trim().clone_into(&mut s.cloud.self_hosted.domain),
	);
	// The placeholders show what an empty field means for this domain.
	let domain = match model.settings.cloud.self_hosted.domain.trim() {
		"" => "<domain>",
		d => d,
	};
	let (api, sandbox) = (format!("https://api.{domain}"), format!("https://<port>-<id>.{domain}"));
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.api_url"),
		&stencil_i18n::tr!("prefs.hosts.optional_when_the_api_is_not_at"),
		&api,
		|s| s.cloud.self_hosted.api_url.clone(),
		|s, v| v.trim().clone_into(&mut s.cloud.self_hosted.api_url),
	);
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.sandbox_url"),
		&stencil_i18n::tr!("prefs.hosts.optional_when_machines_are_not_under_the"),
		&sandbox,
		|s| s.cloud.self_hosted.sandbox_url.clone(),
		|s, v| v.trim().clone_into(&mut s.cloud.self_hosted.sandbox_url),
	);
	// The key never touches settings.json: the field only writes it to the
	// secret store, and the row shows whether one is there (read once, off
	// the UI thread: the keychain may block).
	if model.api_key_saved.is_none() && !model.api_key_busy {
		crate::view::defer(doc, |app| key_op(app, KeyOp::Read));
	}
	let (saved, busy) = (model.api_key_saved, model.api_key_busy);
	let hint = match saved {
		Some(true) => stencil_i18n::tr!("prefs.hosts.saved_in_your_keychain_type_a_new"),
		Some(false) => stencil_i18n::tr!("prefs.hosts.saved_in_your_keychain_never_in_settings"),
		None => stencil_i18n::tr!("prefs.hosts.reading_your_keychain"),
	};
	let ctl = row(doc, prefs, sec, &stencil_i18n::tr!("prefs.hosts.api_key"), &hint);
	let placeholder = if saved == Some(true) {
		stencil_i18n::tr!("prefs.hosts.saved_type_to_replace")
	} else {
		stencil_i18n::tr!(
			"prefs.hosts.paste_key_then",
			shortcut = crate::view::keymap::chord_label("enter")
		)
		.into()
	};
	let input = doc.create(Tag::Input);
	doc.append(ctl, input);
	ui!(patch doc, input =>
		<input class="pf-in" type="password" placeholder={placeholder.clone()} autocomplete="off"
			spellcheck="false" aria-label={stencil_i18n::tr!("prefs.hosts.api_key")} title={stencil_i18n::tr!(
				"prefs.hosts.api_key_2",
				shortcut = crate::view::keymap::chord_label("enter")
			)}
			on:keydown={move |doc: &mut Document, ev: &mut Event| {
				if ev.key != Some(Key::Enter) {
					return;
				}
				ev.prevent();
				let key = doc.input_value(ev.current).trim().to_owned();
				let busy = super::with_model(doc, prefs, |m| m.api_key_busy);
				if key.is_empty() || busy {
					return;
				}
				doc.set_input_value(ev.current, "");
				crate::view::defer(doc, move |app| key_op(app, KeyOp::Store(key)));
			}}/>
	);
	if saved == Some(true) && !busy {
		let btn = doc.create(Tag::Button);
		doc.append(ctl, btn);
		ui!(patch doc, btn =>
			<button class="btn sm" title={stencil_i18n::tr!("prefs.hosts.clear_the_saved_api_key")} aria-label={stencil_i18n::tr!("prefs.hosts.clear_api_key")}
				on:click={|doc: &mut Document, _| crate::view::defer(doc, |app| key_op(app, KeyOp::Clear))}>{stencil_i18n::tr!("prefs.hosts.clear")}</button>
		);
	}
	text(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("prefs.hosts.machine_template"),
		&stencil_i18n::tr!("prefs.hosts.the_template_s_alias_vmon_teams_write"),
		"tern",
		|s| s.cloud.self_hosted.template.clone(),
		|s, v| v.trim().clone_into(&mut s.cloud.self_hosted.template),
	);
	if model.settings.cloud.self_hosted.insecure() {
		let warn = doc.create(Tag::Div);
		doc.append(sec, warn);
		ui!(patch doc, warn =>
			<div class="pf-status warn" role="note"><i:warn/><span>{stencil_i18n::tr!("prefs.hosts.plain_http_sends_your_api_key_and")}</span></div>
		);
	}
}

/// What the Cloud section knows of the self-hosted API key in the secret
/// store ([`API_KEY_ACCOUNT`](crate::settings::cloud::API_KEY_ACCOUNT)):
/// never the key itself, only whether one is saved.
#[cfg(desktop)]
#[derive(Default)]
pub struct ApiKey {
	/// Whether a key is saved; `None` until the first read lands.
	saved:   Option<bool>,
	/// The running read, store or clear: whether a key is saved after it.
	running: Option<flume::Receiver<Result<bool, String>>>,
}

#[cfg(cloud)]
impl ApiKey {
	/// Current `(saved, busy)` state for the model snapshot.
	pub(super) fn status(&self) -> (Option<bool>, bool) {
		(self.saved, self.running.is_some())
	}
}

/// What to do with the API key in the secret store.
#[cfg(cloud)]
enum KeyOp {
	/// See whether one is saved.
	Read,
	/// Save this one.
	Store(String),
	/// Delete it.
	Clear,
}

/// Runs `op` against the secret store on a thread (calls may block on the
/// keychain); [`poll`] applies the outcome. One at a time.
#[cfg(cloud)]
fn key_op(app: &mut Tern, op: KeyOp) {
	use crate::settings::cloud::API_KEY_ACCOUNT;
	if app.prefs.api_key.running.is_some() {
		return;
	}
	let (tx, rx) = flume::bounded(1);
	let wake = app.service_wake(crate::view::services::Capability::Prefs);
	let secrets = stencil_secrets::secrets();
	let spawned =
		stencil_thread::Builder::new("tern-api-key", stencil_thread::Qos::User).spawn(move || {
			let result = match op {
				KeyOp::Read => secrets.get(API_KEY_ACCOUNT).map(|k| k.is_some()),
				KeyOp::Store(key) => secrets.set(API_KEY_ACCOUNT, key.as_bytes()).map(|()| true),
				KeyOp::Clear => secrets.delete(API_KEY_ACCOUNT).map(|_| false),
			};
			let _ = tx.send(result.map_err(|e| e.to_string()));
			wake.wake();
		});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot start the API key worker");
		return;
	}
	app.prefs.api_key.running = Some(rx);
}

/// Applies a finished API key read, store or clear: the row shows the new
/// state; a failure says so in a toast.
#[cfg(desktop)]
pub fn poll(app: &mut Tern) {
	let Some(rx) = &app.prefs.api_key.running else {
		return;
	};
	let result = match rx.try_recv() {
		Ok(result) => result,
		Err(flume::TryRecvError::Empty) => return,
		Err(_) => Err(stencil_i18n::tr!("prefs.hosts.the_keychain_call_stopped").into_owned()),
	};
	app.prefs.api_key.running = None;
	match result {
		Ok(saved) => app.prefs.api_key.saved = Some(saved),
		Err(error) => {
			tracing::warn!(%error, "E2B API key in the secret store");
			// Unknown after a failed read; unchanged after a failed write.
			app.prefs.api_key.saved.get_or_insert(false);
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Error,
				&stencil_i18n::tr!("prefs.hosts.cannot_reach_your_keychain"),
				&error,
			);
		},
	}
	super::refresh(app);
	app.render();
}

/// The pinned host keys, each with Forget.
#[cfg(native)]
fn known(doc: &mut Document, prefs: kit::Prefs, model: &TernPrefsModel) {
	use stencil_net::pins::KnownHosts;
	let sec = section(doc, prefs, &stencil_i18n::tr!("prefs.hosts.host_keys"));
	let path = known_path(model);
	let entries = path
		.as_ref()
		.map_or_default(|p| KnownHosts::at(p).entries());
	let list = stencil_kit::prefs::EditableList::mount(
		doc,
		sec,
		entries.len(),
		&stencil_i18n::tr!("prefs.hosts.no_keys_pinned_yet_tern_shows_a"),
	);
	for (authority, fingerprint) in entries {
		let (label, forget) = (
			stencil_i18n::tr!(
				"prefs.hosts.forget_the_key_of_authority",
				authority = stencil_i18n::Arg::display(&(authority))
			),
			authority.clone(),
		);
		let path = path.clone();
		let row = list.row(doc, "tn-pk");
		ui!(patch doc, row =>
			<div class="pf-item tn-pk">
				<i:key/>
				<span class="tn-pk-host">{authority}</span>
				<span class="tn-pk-fp" title={fingerprint.clone()}>{fingerprint}</span>
			</div>
		);
		stencil_kit::prefs::EditableList::action(
			doc,
			row,
			Icon::Trash,
			&label,
			&label,
			move |doc: &mut Document| {
				let path = path.clone();
				let forget = forget.clone();
				crate::view::defer(doc, move |app| {
					if let Some(path) = &path
						&& let Err(error) = KnownHosts::at(path).forget(&forget)
					{
						stencil_kit::toast_level(
							&mut app.ui,
							stencil_kit::ToastLevel::Error,
							&stencil_i18n::tr!("prefs.hosts.could_not_forget_the_key"),
							&error.to_string(),
						);
					}
					super::refresh(app);
					app.render();
				});
			},
		);
	}
}
