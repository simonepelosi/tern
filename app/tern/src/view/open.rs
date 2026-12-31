//! `tern open` from the programs this window runs itself (a headless session, a
//! window without its daemon), and from its daemons' panes, relayed by the
//! daemon; see [`crate::daemon::open`].
//!
//! The window opens the files as its own open would, plugins' routes first
//! ([`file::open_from`]) and, for
//! `--wait`, answers again once every block closed, telling the command about
//! unsaved changes on the way (so a window closing mid-wait still says whether
//! they were discarded).
//!
//! `tern download` and `tern upload` in a remote host's pane come the same
//! way and go to [`super::transfer`], which answers once the files are in
//! place; the files of this machine's own panes are here already.
//!
//! So does the feedback an agent drafts with `tern mcp`, which opens in the
//! report dialog ([`super::report`]) for the user to send or discard.

use std::path::PathBuf;

use stencil_git::{
	model::ReviewSource,
	repos::{Opening, Place as RepoPlace},
};
use stencil_i18n::tr;
use stencil_ui::NodeId;

use super::{
	Tern, file,
	reactive::{self, Change, Phase, Reaction},
	services::Capability,
};
use crate::{
	daemon::open::{Incoming, Place, Replier, Reply, Request, Review, Transfer, Watch},
	plugins::Origin,
	session::{
		Pane,
		file::{FileRef, Open, Where},
		hosts::{self, HostId},
	},
};

/// The `tern open --wait` commands waiting on this window.
#[derive(Default)]
pub struct Opens {
	/// Each command's blocks.
	waits:   Vec<Wait>,
	/// Each `tern review` waiting for its branch and base to be read.
	reviews: Vec<PendingReview>,
}

impl Opens {
	/// The checkouts `tern review` commands wait on, kept open for them.
	pub(in crate::view) fn reviewing(&self) -> impl Iterator<Item = &RepoPlace> {
		self.reviews.iter().map(|pending| &pending.place)
	}
}

/// One `tern open --wait`.
struct Wait {
	/// Its connection.
	reply:     Replier,
	/// The blocks still open.
	watches:   Vec<Watch>,
	/// One had unsaved changes, as last told.
	dirty:     bool,
	/// One closed with its changes discarded.
	discarded: bool,
}

/// One `tern review` waiting for its branch and base to be read.
struct PendingReview {
	/// Its connection.
	reply:      Replier,
	/// What was asked.
	review:     Review,
	/// The directory asked about on its host, then the checkout holding it.
	place:      RepoPlace,
	/// The comparison asked for (`RepoSession::compare_branch`), once the
	/// checkout was found.
	comparison: Option<u64>,
	/// The pane the command ran in, whose session the tab opens in.
	near:       Option<u64>,
	/// The launcher's token when `--focus` asks the window to come forward.
	activate:   Option<String>,
}

/// The installer the shell calls once, after the mounts and before the
/// first frame: the reaction that follows the blocks `tern open --wait`
/// waits on, and the subscription that opens what an Open wake asks for.
pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.ui.body();
	reactive::install::<OpenView>(&mut app.ui, owner, ());
	app.subscribe(owner, &[Capability::Open], poll);
}

/// The body's render-phase view ([`sync`]): it mounts nothing itself, and
/// the commands it answers hang off the panes.
struct OpenView;

impl Reaction for OpenView {
	type Props = ();

	const PHASE: Phase = Phase::Dialogs;

	fn react(app: &mut Tern, _owner: NodeId, _props: &(), _change: Change) {
		sync(app);
	}
}

/// Opens what `tern open` asked since the last call (on the window's
/// wake): through this window's socket, then relayed by its daemons.
pub fn poll(app: &mut Tern) {
	let own = app
		.session
		.take_opens()
		.into_iter()
		.map(|i| (hosts::LOCAL, i));
	let relayed = app.session.out.take_relayed_opens();
	for (host, incoming) in own.chain(relayed).collect::<Vec<_>>() {
		answer(app, host, incoming);
	}
}

/// Answers one `tern open` from a pane of host `host`: the blocks it
/// opened (none for files a plugin's route handled), then with `--wait`
/// their closing; or why nothing opened.
pub(super) fn answer(app: &mut Tern, host: HostId, Incoming { request, mut reply }: Incoming) {
	if let Some(transfer) = request.transfer {
		start_transfer(app, host, transfer, reply);
		return;
	}
	if let Some(review) = request.review {
		start_review(app, host, request.pane, request.activation_token, review, reply);
		return;
	}
	if let Some(feedback) = request.feedback {
		reply.send(&match super::report::draft(app, feedback) {
			Ok(()) => Reply::Drafted,
			Err(error) => Reply::Failed { error },
		});
		return;
	}
	let watches = match open(app, &request, host) {
		Ok(watches) => watches,
		Err(error) => {
			tracing::warn!(error = %error, "cannot open requested files");
			reply.send(&Reply::Failed { error });
			return;
		},
	};
	// A preview leaves the focus where it is, and another machine's token
	// means nothing to this one's compositor. With no block shown, a route
	// took the files: whether a URL it chose opened in this window or in the
	// browser is not known here, so the window stays where it is.
	if let Some(token) = request.activation_token
		&& request.place != Place::Preview
		&& !watches.is_empty()
		&& hosts::on_this_machine(host)
	{
		// A hidden quick terminal shows by its own means, keyboard included.
		#[cfg(target_os = "linux")]
		super::quick::reveal(app);
		app.system.activate_app_with_token(token);
	}
	let blocks = watches.iter().map(|w| w.block).collect();
	if !reply.send(&Reply::Opened { blocks }) || !request.wait {
		return;
	}
	// Routes took every file: no block to wait on.
	if watches.is_empty() {
		reply.send(&Reply::Closed { discarded: false });
		return;
	}
	app.opens
		.waits
		.push(Wait { reply, watches, dirty: false, discarded: false });
}

/// Starts `tern download` or `tern upload` from a pane of host `host`;
/// `reply` hears where the files went, or why not.
fn start_transfer(app: &mut Tern, host: HostId, transfer: Transfer, mut reply: Replier) {
	if hosts::on_this_machine(host) {
		let error = tr!(
			"stage.open.the_pane_s_files_are_on_already",
			hosts_this_machine = hosts::this_machine().as_ref(),
		);
		reply.send(&Reply::Failed { error });
		return;
	}
	#[cfg(hosts)]
	match transfer {
		Transfer::Download { files } => super::transfer::download(app, host, files, Some(reply)),
		Transfer::Upload { dir } => super::transfer::pick_upload(app, host, dir, Some(reply)),
	}
	#[cfg(not(hosts))]
	{
		let _ = (app, transfer);
		let error = tr!("stage.open.tern_on_a_phone_or_tablet_can").into_owned();
		reply.send(&Reply::Failed { error });
	}
}

/// Starts a `tern review` asked for in pane `near`: once `review`'s checkout
/// is found, its branch and base read, its review opens in a tab and `reply`
/// hears its block, or why there is none ([`advance_review`]).
fn start_review(
	app: &mut Tern,
	host: HostId,
	near: Option<u64>,
	token: Option<String>,
	review: Review,
	reply: Replier,
) {
	let place = RepoPlace::new(host, PathBuf::from(&review.path));
	let activate = token.filter(|_| review.focus && hosts::on_this_machine(host));
	// A directory that held no repository the last time may hold one now.
	app.session.repos.retry(&place);
	let mut pending = PendingReview { reply, review, place, comparison: None, near, activate };
	if !advance_review(app, &mut pending) {
		app.opens.reviews.push(pending);
	}
}

/// Opens `pending`'s review once its comparison is read, answering its
/// command; says whether it is done. One that fails changes no review.
fn advance_review(app: &mut Tern, pending: &mut PendingReview) -> bool {
	let opened = match compared(app, pending) {
		None => return false,
		Some(Err(error)) => Err(error),
		Some(Ok(source)) => {
			let Review { name, focus, .. } = &pending.review;
			let root = pending.place.clone();
			super::git::review::open_in_tab(app, root, source, pending.near, name.as_deref(), *focus)
				.ok_or_else(|| tr!("stage.open.review_has_no_session").into_owned())
		},
	};
	pending.reply.send(&match opened {
		Ok(id) => {
			if let Some(token) = pending.activate.take() {
				app.system.activate_app_with_token(token);
			}
			Reply::Opened { blocks: vec![id] }
		},
		Err(error) => Reply::Failed { error },
	});
	true
}

/// The branch checked out in `pending`'s checkout now, compared with its
/// base, or why it cannot be; `None` while that is read.
fn compared(app: &mut Tern, pending: &mut PendingReview) -> Option<Result<ReviewSource, String>> {
	let repos = &mut app.session.repos;
	if let Some(ticket) = pending.comparison
		&& let (Some(repo), _) = repos.split(&pending.place)
	{
		return repo.take_comparison(ticket);
	}
	// Not asked yet, or the repository closed since (its host's link was
	// replaced).
	match repos.open(&pending.place) {
		Opening::Failed(error) => return Some(Err(error)),
		Opening::Finding => return None,
		Opening::Open(root) => pending.place = root,
	}
	let base = pending.review.base.clone();
	repos.with(&pending.place, |repo, _| pending.comparison = Some(repo.compare_branch(base)));
	None
}

/// Opens `request`'s files on host `host`: the first beside the pane that
/// asked (a file already open is focused instead, unless a split or tab is
/// asked for), the rest stacked after it; the first takes focus unless it
/// is a preview. A plugin route may open a plugin block instead, or handle
/// a file itself (no block shows it then). The blocks, each with its file.
fn open(app: &mut Tern, request: &Request, host: HostId) -> Result<Vec<Watch>, String> {
	let _span = tracing::debug_span!("open_request", count = request.files.len()).entered();
	if let Some(why) = &request.crash {
		let pane = request
			.pane
			.ok_or_else(|| tr!("stage.open.crash_pane_needs_a_pane").into_owned())?;
		super::stage::crash_pane(app, pane, why)?;
		// It shows no file; `tern debug crash-pane` never waits.
		return Ok(vec![Watch::new(pane, "")]);
	}
	// `tern db`: a database with its command-line startup.
	if let Some(db) = &request.database {
		if let Some(beside) = request.pane.filter(|&p| app.session.pane(p).is_some()) {
			app.session.focus(beside);
		}
		let how = match request.place {
			Place::Tab => Where::Tab,
			Place::Down => Where::Below,
			Place::Right => Where::Beside,
			Place::Default | Place::Preview => Where::Default,
		};
		return super::sqlite::open_with(
			app,
			std::path::Path::new(&db.path),
			db.read_only,
			Some(db.startup.clone()),
			how,
		)
		.map(|id| vec![Watch::new(id, &db.path)])
		.ok_or_else(|| {
			tr!(
				"stage.open.cannot_open_in_a_sqlite_block",
				db_path = stencil_i18n::Arg::display(&db.path),
			)
		});
	}
	if request.place == Place::Preview && request.files.len() > 1 {
		return Err(tr!("stage.open.a_preview_shows_one_file").into_owned());
	}
	let near = request.pane.filter(|&p| app.session.pane(p).is_some());
	// A preview keeps the focus where the user has it: the asking pane is
	// focused only to place the block beside it, in its own tab and session.
	let kept = (request.place == Place::Preview)
		.then(|| app.session.focus_id())
		.flatten();
	let mut blocks: Vec<Watch> = Vec::with_capacity(request.files.len());
	for target in &request.files {
		let file = FileRef { host, path: target.path.clone().into() };
		let how = match (request.place, blocks.len()) {
			(Place::Preview, _) => Where::Preview,
			(Place::Default, _) if !app.session.blocks_showing(&file).is_empty() => Where::Default,
			(Place::Tab, 0) => Where::Tab,
			(Place::Down, 0) => Where::Below,
			(Place::Default | Place::Right, 0) | (Place::Down, _) => Where::Beside,
			_ => Where::Below,
		};
		// Beside the pane that asked, then after the block before.
		if let Some(beside) = blocks.last().map(|w| w.block).or(near) {
			app.session.focus(beside);
		}
		let open = Open { file, line: target.line.map(Into::into), col: target.col, how };
		match file::open_from(app, open, Origin::Cli) {
			file::Opened::Block(id) => blocks.push(Watch::new(id, &target.path)),
			// A plugin's route took it: nothing more for Tern to open.
			file::Opened::Routed => {},
			file::Opened::Failed => {
				return Err(tr!(
					"stage.open.cannot_open_in_a_file_block",
					target_path = stencil_i18n::Arg::display(&target.path),
				));
			},
		}
	}
	if request.place != Place::Preview
		&& let Some(first) = blocks.first()
	{
		app.session.focus(first.block);
		app.render();
	} else if let Some(kept) = kept
		&& app.session.focus_id() != Some(kept)
	{
		app.session.focus(kept);
		app.render();
	}
	Ok(blocks)
}

/// Follows the blocks waited on (each render): says when one turns dirty
/// or clean, and answers once all closed. A command that went away is
/// forgotten.
pub fn sync(app: &mut Tern) {
	let mut reviews = std::mem::take(&mut app.opens.reviews);
	reviews.retain_mut(|pending| !advance_review(app, pending));
	app.opens.reviews = reviews;
	let Tern { opens, session, .. } = app;
	opens.waits.retain_mut(|wait| {
		let discarded = &mut wait.discarded;
		wait.watches.retain_mut(|w| {
			let pane = session.pane(w.block);
			// A plugin block a route opened instead is waited on until it
			// closes.
			if pane.is_some_and(|p| p.plugin.is_some()) {
				return true;
			}
			let shown = pane.and_then(Pane::file).filter(|b| w.shows(&b.file.path));
			if let Some(block) = shown {
				w.saw(block.dirty);
				true
			} else if session
				.page_file(w.block)
				.is_some_and(|file| w.shows(&file.path))
			{
				// The block went to the file's page, or opened as it.
				w.saw(false);
				true
			} else {
				*discarded |= w.discarded();
				false
			}
		});
		if wait.watches.is_empty() {
			wait
				.reply
				.send(&Reply::Closed { discarded: wait.discarded });
			return false;
		}
		let dirty = wait.watches.iter().any(Watch::dirty);
		if dirty == wait.dirty {
			return true;
		}
		wait.dirty = dirty;
		wait.reply.send(&Reply::Dirty { dirty })
	});
}

#[cfg(test)]
mod tests {
	use std::{
		io,
		path::{Path, PathBuf},
		process::Command as Process,
		time::{Duration, Instant},
	};

	use stencil_git::model::ReviewSource;

	use super::*;
	use crate::{
		daemon::open::{self as cli, Database, Listener, Opened, Target},
		session::Session,
		settings::Settings,
	};

	/// The reporter's route: `tern open` of a `…route-test` file is the
	/// plugin's alone.
	const ROUTE: &str = r#"
		local tern = require("tern")
		tern.route.open(function(req)
			if req.origin == "cli" and string.find(req.path, "route%-test$") then
				return { handled = true }
			end
			return nil
		end)
	"#;

	/// A window with the route, its two files (one the route takes), and
	/// the directories holding them.
	fn window() -> (Tern, PathBuf, PathBuf, [tempfile::TempDir; 2]) {
		let files = tempfile::tempdir().expect("tmp");
		let plugin = tempfile::tempdir().expect("tmp");
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, files.path().to_path_buf(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		crate::plugins::load_entry(&mut app, plugin.path(), "router", ROUTE);
		// Opens resolve this machine's paths to canonical ones (macOS's
		// `/var` is `/private/var`).
		let dir = files.path().canonicalize().expect("dir");
		let (routed, plain) = (dir.join("route-test"), dir.join("plain.txt"));
		std::fs::write(&routed, "hi\n").expect("write");
		std::fs::write(&plain, "plain\n").expect("write");
		(app, routed, plain, [files, plugin])
	}

	/// `tern open` of `paths` through the window's own socket, as the
	/// command runs it, the window answering; what the command gets.
	fn tern_open(app: &mut Tern, paths: &[&PathBuf], wait: bool) -> io::Result<Opened> {
		send(app, request(paths, wait))
	}

	/// The request `tern open` makes for `paths`, without a token.
	fn request(paths: &[&PathBuf], wait: bool) -> Request {
		Request {
			files: paths
				.iter()
				.map(|p| Target { path: p.to_string_lossy().into_owned(), line: None, col: None })
				.collect(),
			place: Place::Default,
			pane: None,
			wait,
			database: None,
			crash: None,
			transfer: None,
			review: None,
			feedback: None,
			activation_token: None,
		}
	}

	/// Sends `request` through the window's own socket, the window answering.
	fn send(app: &mut Tern, request: Request) -> io::Result<Opened> {
		let listener = Listener::start(stencil_thread::Wake::Noop).expect("listener");
		let socket = listener.socket().to_path_buf();
		let command = stencil_thread::Builder::new("test-tern-open", stencil_thread::Qos::User)
			.spawn(move || cli::in_window(&socket, &request))
			.expect("spawn");
		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			let taken = listener.take();
			if !taken.is_empty() {
				for incoming in taken {
					answer(app, hosts::LOCAL, incoming);
				}
				break;
			}
			assert!(Instant::now() < deadline, "the request reaches the window");
			std::thread::sleep(Duration::from_millis(5));
		}
		command.join().expect("the command")
	}

	/// A `tern open` a plugin's route handles opens nothing more and
	/// succeeds (the command exits 0); with other files those still open,
	/// and `--wait` on routed files alone returns at once.
	#[test]
	fn a_cli_open_a_route_handled_succeeds_and_opens_nothing_more() {
		let (mut app, routed, plain, _dirs) = window();

		let opened = tern_open(&mut app, &[&routed], false).expect("a handled open succeeds");
		assert_eq!(opened, Opened { blocks: Vec::new(), discarded: false });
		assert!(
			app.session
				.blocks_showing(&FileRef::local(&routed))
				.is_empty(),
			"the built-in open did not run for the handled file"
		);

		let opened = tern_open(&mut app, &[&routed, &plain], false).expect("a mixed open succeeds");
		assert_eq!(opened.blocks.len(), 1, "only the unhandled file opened");
		assert_eq!(app.session.blocks_showing(&FileRef::local(&plain)), opened.blocks);
		assert!(
			app.session
				.blocks_showing(&FileRef::local(&routed))
				.is_empty()
		);

		let waited = tern_open(&mut app, &[&routed], true).expect("a handled --wait returns");
		assert_eq!(waited, Opened { blocks: Vec::new(), discarded: false });
	}

	/// Which activations the window asked the system for, each by whether it
	/// carried a launcher's token.
	fn activations(app: &Tern) -> Vec<bool> {
		app.system.json()["log"]
			.as_array()
			.expect("a log")
			.iter()
			.filter(|entry| entry["op"] == "activate-app")
			.map(|entry| entry["token"] == true)
			.collect()
	}

	/// The window raises itself only for an open that carries a token and
	/// showed a file: never without one, for a preview, or when nothing
	/// opened, and a failed open leaves no token for a later one.
	#[test]
	fn only_an_open_with_a_token_that_shows_a_file_raises_the_window() {
		let (mut app, _routed, plain, [files, _plugin]) = window();
		let with_token = |request: Request| Request {
			activation_token: Some(String::from("launcher-token")),
			..request
		};

		let broken = Database {
			path: files
				.path()
				.join("missing.sqbpro")
				.to_string_lossy()
				.into_owned(),
			..Database::default()
		};
		let failed = Request { database: Some(broken), ..request(&[], false) };
		send(&mut app, with_token(failed)).expect_err("nothing to open");
		tern_open(&mut app, &[&plain], false).expect("opens");
		let preview = Request { place: Place::Preview, ..request(&[&plain], false) };
		send(&mut app, with_token(preview)).expect("previews");
		assert_eq!(activations(&app), Vec::<bool>::new());

		send(&mut app, with_token(request(&[&plain], false))).expect("opens");
		assert_eq!(activations(&app), [true]);
	}

	/// Runs `git ARGS…` in `dir` with a pinned identity and no user config.
	fn review_git(dir: &Path, args: &[&str]) {
		let output = Process::new("git")
			.arg("-C")
			.arg(dir)
			.args(args)
			.env("GIT_CONFIG_GLOBAL", "/dev/null")
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("GIT_AUTHOR_NAME", "Tern Test")
			.env("GIT_AUTHOR_EMAIL", "tern@example.invalid")
			.env("GIT_COMMITTER_NAME", "Tern Test")
			.env("GIT_COMMITTER_EMAIL", "tern@example.invalid")
			.output()
			.expect("git runs");
		assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
	}

	/// A checkout on `feature` with `develop` and `main` as other branches.
	fn review_repo() -> (tempfile::TempDir, PathBuf) {
		let dir = tempfile::tempdir().expect("tmp");
		let root = dir.path().canonicalize().expect("canonical");
		review_git(&root, &["init", "-q", "-b", "main"]);
		std::fs::write(root.join("base.txt"), "base\n").expect("write");
		review_git(&root, &["add", "base.txt"]);
		review_git(&root, &["commit", "-q", "-m", "base"]);
		review_git(&root, &["branch", "develop"]);
		review_git(&root, &["checkout", "-q", "-b", "feature"]);
		std::fs::write(root.join("feature.txt"), "feature\n").expect("write");
		review_git(&root, &["add", "feature.txt"]);
		review_git(&root, &["commit", "-q", "-m", "feature"]);
		(dir, root)
	}

	/// A window on a checkout on `feature`.
	fn review_window() -> (Tern, PathBuf, tempfile::TempDir) {
		let (dir, root) = review_repo();
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, root.clone(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		(app, root, dir)
	}

	/// Sends `tern review` for `path` through the window's own socket and
	/// answers until the command returns.
	fn review_send(
		app: &mut Tern,
		path: &Path,
		base: Option<&str>,
		name: Option<&str>,
		focus: bool,
		near: Option<u64>,
	) -> io::Result<Opened> {
		let request = Request {
			files:            Vec::new(),
			place:            Place::Default,
			pane:             near,
			wait:             false,
			database:         None,
			crash:            None,
			transfer:         None,
			feedback:         None,
			review:           Some(Review {
				path: path.to_string_lossy().into_owned(),
				base: base.map(str::to_owned),
				name: name.map(str::to_owned),
				focus,
			}),
			activation_token: None,
		};
		let listener = Listener::start(stencil_thread::Wake::Noop).expect("listener");
		let socket = listener.socket().to_path_buf();
		let command = stencil_thread::Builder::new("test-tern-review", stencil_thread::Qos::User)
			.spawn(move || cli::in_window(&socket, &request))
			.expect("spawn");
		let deadline = Instant::now() + Duration::from_secs(15);
		loop {
			for incoming in listener.take() {
				answer(app, hosts::LOCAL, incoming);
			}
			app.session.poll_git();
			sync(app);
			if command.is_finished() {
				break;
			}
			assert!(Instant::now() < deadline, "the review request answers");
			std::thread::sleep(Duration::from_millis(5));
		}
		command.join().expect("the command")
	}

	/// `tern review` opens a branch review of the checkout root in a named
	/// background tab, against the chosen base, and leaves the shown tab and
	/// focus alone.
	#[test]
	fn a_review_request_opens_a_named_background_tab_against_the_base() {
		let (mut app, root, _dir) = review_window();
		let sub = root.join("sub");
		std::fs::create_dir(&sub).expect("subdir");
		let user = app.session.focus_id().expect("a focused pane");
		let shown = app.session.tab().map(|tab| tab.id);
		let opened =
			review_send(&mut app, &sub, Some("develop"), Some("Feature review"), false, Some(user))
				.expect("the review opens");
		assert_eq!(opened.blocks.len(), 1);
		let id = opened.blocks[0];
		let block = app.session.pane(id).and_then(Pane::git).expect("a review");
		assert!(block.review);
		assert_eq!(block.root, root, "the checkout root, not the subdirectory");
		assert_eq!(
			block.source.clone(),
			Some(ReviewSource::Branch {
				tip:  String::from("feature"),
				base: Some(String::from("develop")),
			})
		);
		let at = app.session.tab_of(id).expect("a review tab");
		assert_eq!(app.session.tabs[at].name.as_deref(), Some("Feature review"));
		assert_ne!(
			app.session.tabs[at].id,
			shown.expect("the shown tab"),
			"the review has a tab of its own"
		);
		assert_eq!(app.session.focus_id(), Some(user), "focus stays on the command pane");
		assert_eq!(app.session.tab().map(|tab| tab.id), shown, "the shown tab stays");
	}

	/// A second `tern review` for the same branch reuses its tab, changes its
	/// base and name, and `focus` reveals it; without a name the old one stays.
	#[test]
	fn a_review_reuses_the_branch_tab_and_focus_reveals_it() {
		let (mut app, root, _dir) = review_window();
		let user = app.session.focus_id().expect("a focused pane");
		let first = review_send(&mut app, &root, Some("develop"), Some("One"), false, Some(user))
			.expect("the review opens");
		let id = first.blocks[0];
		let tabs = app.session.tabs.len();
		let second = review_send(&mut app, &root, Some("main"), Some("Two"), false, Some(user))
			.expect("the review is reused");
		assert_eq!(second.blocks, first.blocks, "the same review");
		assert_eq!(app.session.tabs.len(), tabs, "no second tab");
		assert_eq!(
			app.session
				.pane(id)
				.and_then(Pane::git)
				.and_then(|block| block.source.clone()),
			Some(ReviewSource::Branch {
				tip:  String::from("feature"),
				base: Some(String::from("main")),
			})
		);
		let at = app.session.tab_of(id).expect("a review tab");
		assert_eq!(app.session.tabs[at].name.as_deref(), Some("Two"));
		assert_eq!(app.session.focus_id(), Some(user));

		let focused = review_send(&mut app, &root, Some("develop"), None, true, Some(user))
			.expect("the review focuses");
		assert_eq!(focused.blocks, vec![id]);
		assert_eq!(app.session.focus_id(), Some(id), "the review is focused");
		let at = app.session.tab_of(id).expect("a review tab");
		assert_eq!(app.session.tab().map(|tab| tab.id), Some(app.session.tabs[at].id));
		assert_eq!(app.session.tabs[at].name.as_deref(), Some("Two"), "no name keeps it");
	}

	/// `tern review` opens in the asking pane's session while the window shows
	/// another, and a glimpse open over what it shows stays.
	#[test]
	fn a_review_from_another_session_leaves_the_shown_one_and_its_glimpse_alone() {
		let (mut app, root, _dir) = review_window();
		let user = app.session.focus_id().expect("a focused pane");
		let asking = app.session.pane_space(user).expect("a session");
		let shown = app.session.new_space(None);
		assert_ne!(asking, shown);
		let (_other, elsewhere) = review_repo();
		app.session.review_git(RepoPlace::local(root), None);
		let glimpse = app.session.glimpse().expect("the review glimpses");
		let tab = app.session.tab().map(|tab| tab.id);

		// A checkout no block shows.
		let opened = review_send(&mut app, &elsewhere, Some("develop"), None, false, Some(user))
			.expect("the review opens");
		let at = app.session.tab_of(opened.blocks[0]).expect("a review tab");
		assert_eq!(app.session.tabs[at].space, asking);
		assert_eq!(app.session.tab().map(|tab| tab.id), tab, "the shown tab stays");
		assert_eq!(app.session.glimpse(), Some(glimpse), "the glimpse stays open");
		assert_eq!(app.session.focus_id(), Some(glimpse.pane), "and focused");
	}

	/// What review `id` reads.
	fn review_source(app: &Tern, id: u64) -> Option<ReviewSource> {
		app.session.pane(id).and_then(Pane::git)?.source.clone()
	}

	/// Branch `tip` against `develop`, as a review's source.
	fn since_develop(tip: &str) -> ReviewSource {
		ReviewSource::Branch { tip: tip.to_owned(), base: Some(String::from("develop")) }
	}

	/// A base Git cannot compare with fails the command: no tab opens, and an
	/// open review of the branch keeps its own base and name.
	#[test]
	fn a_review_against_an_unknown_base_fails_and_changes_no_review() {
		let (mut app, root, _dir) = review_window();
		let user = app.session.focus_id();
		let tabs = app.session.tabs.len();
		let error =
			review_send(&mut app, &root, Some("typo"), None, false, user).expect_err("no such base");
		assert!(error.to_string().contains("typo"), "{error}");
		assert_eq!(app.session.tabs.len(), tabs);

		let opened = review_send(&mut app, &root, Some("develop"), Some("Good"), false, user)
			.expect("the review opens");
		let id = opened.blocks[0];
		review_send(&mut app, &root, Some("typo"), Some("Bad"), true, user)
			.expect_err("no such base");
		assert_eq!(review_source(&app, id), Some(since_develop("feature")));
		let at = app.session.tab_of(id).expect("a review tab");
		assert_eq!(app.session.tabs[at].name.as_deref(), Some("Good"));
		assert_eq!(app.session.focus_id(), user);
	}

	/// A review asked for right after `git switch` reads the new branch from
	/// a repository open already, and both branches' reviews keep their files
	/// however the user goes between their tabs.
	#[test]
	fn a_review_after_a_branch_switch_reads_the_new_branch_beside_the_old_review() {
		let (mut app, root, _dir) = review_window();
		let user = app.session.focus_id();
		let open = |app: &mut Tern| {
			review_send(app, &root, Some("develop"), None, false, user)
				.expect("the review opens")
				.blocks[0]
		};
		let first = open(&mut app);
		review_git(&root, &["checkout", "-q", "-b", "other"]);
		let second = open(&mut app);
		assert_ne!(first, second, "another branch, another review");
		assert_eq!(review_source(&app, first), Some(since_develop("feature")));
		assert_eq!(review_source(&app, second), Some(since_develop("other")));

		let place = RepoPlace::local(root);
		for id in [first, second, first] {
			app.session.focus(id);
			app.render();
			let source = review_source(&app, id).expect("a branch");
			let deadline = Instant::now() + Duration::from_secs(15);
			let read = |app: &Tern| {
				let repo = app.session.repos.get(&place)?;
				repo.review(&source)?.detail.clone()
			};
			while read(&app).is_none() {
				assert!(Instant::now() < deadline, "review {id} reads its files");
				std::thread::sleep(Duration::from_millis(5));
				app.poll();
				app.render();
			}
		}
	}

	/// A directory that was no checkout fails, and is looked at again by the
	/// next command.
	#[test]
	fn a_review_finds_a_repository_made_after_one_failed() {
		let (mut app, _root, _dir) = review_window();
		let user = app.session.focus_id();
		let dir = tempfile::tempdir().expect("tmp");
		let root = dir.path().canonicalize().expect("canonical");
		review_send(&mut app, &root, Some("develop"), None, false, user)
			.expect_err("no repository yet");

		review_git(&root, &["init", "-q", "-b", "develop"]);
		review_git(&root, &["commit", "-q", "--allow-empty", "-m", "base"]);
		review_git(&root, &["checkout", "-q", "-b", "feature"]);
		review_git(&root, &["commit", "-q", "--allow-empty", "-m", "feature"]);
		let opened = review_send(&mut app, &root, Some("develop"), None, false, user)
			.expect("the review opens");
		assert_eq!(review_source(&app, opened.blocks[0]), Some(since_develop("feature")));
	}

	/// A detached HEAD cannot be reviewed as a branch; the request names why.
	#[test]
	fn a_review_request_on_a_detached_checkout_fails() {
		let (mut app, root, _dir) = review_window();
		let user = app.session.focus_id().expect("a focused pane");
		review_git(&root, &["checkout", "-q", "--detach"]);
		let error = review_send(&mut app, &root, Some("develop"), None, false, Some(user))
			.expect_err("detached HEAD fails");
		assert!(error.to_string().contains("HEAD is detached"), "{error}");
	}
}
