//! Send to cloud's two halves end to end with real git. `Capture` snapshots a
//! clone with an unpushed commit, a staged edit, an unstaged edit, an
//! unstaged deletion, an untracked file and an ignored `.env` to include
//! (and an ignored `build/` not to), without touching it; `tern cloud
//! apply` rebuilds the checkout under a throwaway home from the thin bundle
//! (cloning the bare remote) and, when the remote is out of reach (exit 3,
//! nothing left behind), from the full one. A tab with two checkouts and two
//! omp conversations lands whole: the omp version that packed them is
//! installed from a build service on the loopback (a stand-in omp that logs
//! its arguments), the sign-ins are imported and deleted, each conversation
//! is unpacked in its pane's folder and `sent.json` says where. Every git
//! and tern here runs with the throwaway home as `HOME` and its own global
//! config, so apply's `--global` writes stay in the test.
#![cfg(all(unix, hosts))]

use std::{
	ffi::OsString,
	io::{BufRead as _, BufReader, Write as _},
	net::TcpListener,
	os::unix::fs::PermissionsExt as _,
	path::{Path, PathBuf},
	process::{Command, Output},
	time::{Duration, Instant},
};

use parking_lot::{Mutex, MutexGuard};
use sha2::{Digest as _, Sha256};
use stencil_git::GitConfig;
use tern::{
	cloud::{
		BUNDLE, JOB_DIR, MANIFEST, NEEDS_HISTORY, REF, SENT, SIGN_INS, archive_name, back,
		bundle_name,
		capture::Capture,
		job,
		machines::{Machine, ProviderId, SentTab},
		manifest::{Checkout as Sent, Conversation, Landed, Manifest, Pane},
		provider::Provider,
		tab::{Layout, Plan},
	},
	daemon::{client::Client, remote::use_settings},
	limits::Limits,
};

use crate::checkout;

/// The tests share the process environment (`HOME`, git's global config),
/// so they run one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A throwaway home, a bare remote with two pushed commits and a clone
/// named `name` with work in progress on `main`.
struct Lab {
	_guard: MutexGuard<'static, ()>,
	_tmp:   tempfile::TempDir,
	/// `HOME` of every git and tern here.
	home:   PathBuf,
	/// The bare remote (`origin` of the clone).
	remote: PathBuf,
	/// The clone being captured.
	work:   PathBuf,
}

/// What a checkout looks like: what apply must reproduce.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Checkout {
	head:     String,
	branch:   String,
	upstream: (String, String),
	/// `git status --porcelain=v2 -z`.
	status:   Vec<u8>,
	/// The staged edit, the unstaged edit.
	edits:    (Vec<u8>, Vec<u8>),
	/// The included ignored file.
	env:      Option<Vec<u8>>,
	/// Whether the ignored `build/` is there.
	build:    bool,
}

impl Lab {
	fn new(name: &str) -> Self {
		let guard = ONE_AT_A_TIME.lock();
		let tmp = tempfile::tempdir().expect("tmp");
		let root = tmp.path().canonicalize().expect("real path");
		let home = root.join("home");
		std::fs::create_dir(&home).expect("home");
		let lab = Self {
			_guard: guard,
			_tmp: tmp,
			home,
			remote: root.join("remote.git"),
			work: root.join(name),
		};
		for (key, value) in lab.env() {
			// SAFETY: the lab lock serializes the tests, and nothing else in
			// this process reads the environment while it is set.
			unsafe { std::env::set_var(key, value) };
		}
		lab.git(&root, &["init", "--bare", "--initial-branch=main", "remote.git"]);
		let seed = root.join("seed");
		lab.git(&root, &["init", "--initial-branch=main", "seed"]);
		lab.git(&seed, &["config", "user.name", "Seed"]);
		lab.git(&seed, &["config", "user.email", "seed@example.com"]);
		write(&seed.join(".gitignore"), b".env\nbuild/\n");
		write(&seed.join("README.md"), b"# one\n");
		write(&seed.join("src/a.txt"), b"a\n");
		write(&seed.join("src/b.txt"), b"b\n");
		write(&seed.join("gone.txt"), b"gone\n");
		lab.git(&seed, &["add", "--all"]);
		lab.git(&seed, &["commit", "--quiet", "-m", "one"]);
		write(&seed.join("README.md"), b"# two\n");
		lab.git(&seed, &["commit", "--quiet", "--all", "-m", "two"]);
		lab.git(&seed, &["remote", "add", "origin", lab.remote.to_str().expect("utf-8")]);
		lab.git(&seed, &["push", "--quiet", "origin", "main"]);
		lab.git(&root, &["clone", "--quiet", "remote.git", name]);
		let work = &lab.work;
		lab.git(work, &["config", "user.name", "Ada"]);
		lab.git(work, &["config", "user.email", "ada@example.com"]);
		write(&work.join("notes.txt"), b"unpushed\n");
		lab.git(work, &["add", "notes.txt"]);
		lab.git(work, &["commit", "--quiet", "-m", "three"]);
		write(&work.join("src/a.txt"), b"a staged\n");
		lab.git(work, &["add", "src/a.txt"]);
		write(&work.join("src/b.txt"), b"b unstaged\n");
		std::fs::remove_file(work.join("gone.txt")).expect("delete");
		write(&work.join("new.txt"), b"untracked\n");
		write(&work.join(".env"), b"SECRET=1\n");
		write(&work.join("build/out.bin"), &[0, 1, 2, 255]);
		lab
	}

	/// The environment every git and tern runs with.
	fn env(&self) -> [(&'static str, OsString); 3] {
		[
			("HOME", self.home.clone().into()),
			("GIT_CONFIG_GLOBAL", self.home.join(".gitconfig").into()),
			("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
		]
	}

	/// `git -C dir args…`, which must succeed: its trimmed output.
	fn git(&self, dir: &Path, args: &[&str]) -> String {
		let output = self.git_output(dir, args);
		assert!(
			output.status.success(),
			"git {} in {}: {}",
			args.join(" "),
			dir.display(),
			String::from_utf8_lossy(&output.stderr)
		);
		String::from_utf8_lossy(&output.stdout).trim().to_owned()
	}

	fn git_output(&self, dir: &Path, args: &[&str]) -> Output {
		Command::new("git")
			.arg("-C")
			.arg(dir)
			.args(args)
			.envs(self.env())
			.output()
			.expect("git runs")
	}

	/// `tern args…` in the home.
	fn tern(&self, args: &[&str]) -> Output {
		Command::new(checkout::tern())
			.args(args)
			.current_dir(&self.home)
			.envs(self.env())
			.output()
			.expect("tern runs")
	}

	/// Puts `manifest` and `files` (each a job file name and where it is
	/// now) in the job directory `<home>/<JOB_DIR>/t` and returns it.
	fn job(&self, manifest: &Manifest, files: &[(&str, &Path)]) -> PathBuf {
		let job = self.home.join(JOB_DIR).join("t");
		std::fs::create_dir_all(&job).expect("job dir");
		write(&job.join(MANIFEST), &serde_json::to_vec_pretty(manifest).expect("json"));
		for (name, path) in files {
			std::fs::copy(path, job.join(name)).expect("file copied");
		}
		job
	}

	/// The job of one checkout, its bundle `bundle` as [`BUNDLE`].
	fn one(&self, checkout: &Sent, bundle: &Path) -> PathBuf {
		let checkout = Sent { bundle: String::from(BUNDLE), ..checkout.clone() };
		self.job(&tab(vec![checkout]), &[(BUNDLE, bundle)])
	}

	/// `tern cloud apply` on the job directory `t`: its exit code.
	fn apply(&self) -> Option<i32> {
		let output = self.tern(&["cloud", "apply", &format!("{JOB_DIR}/t")]);
		eprintln!(
			"tern cloud apply:\n{}{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
		output.status.code()
	}

	fn checkout(&self, dir: &Path) -> Checkout {
		Checkout {
			head:     self.git(dir, &["rev-parse", "HEAD"]),
			branch:   self.git(dir, &["symbolic-ref", "--short", "HEAD"]),
			upstream: (
				self.git(dir, &["config", "branch.main.remote"]),
				self.git(dir, &["config", "branch.main.merge"]),
			),
			status:   self
				.git_output(dir, &["status", "--porcelain=v2", "-z"])
				.stdout,
			edits:    (
				std::fs::read(dir.join("src/a.txt")).expect("a"),
				std::fs::read(dir.join("src/b.txt")).expect("b"),
			),
			env:      std::fs::read(dir.join(".env")).ok(),
			build:    dir.join("build").exists(),
		}
	}

	/// Captures the clone, which stays as it was, and returns the capture
	/// with its thin bundle.
	fn capture(&self, before: &Checkout) -> (Capture, PathBuf) {
		let mut capture = Capture::new(&self.work, &[String::from("**/.env")], GitConfig::default())
			.expect("capture");
		let bundle = capture.bundle(false).expect("bundle");
		assert!(!capture.checkout.full);
		assert_eq!(self.checkout(&self.work), *before, "the clone was touched");
		assert!(
			!self
				.git_output(&self.work, &["show-ref", "--verify", "--quiet", REF])
				.status
				.success(),
			"the bundle ref stayed behind"
		);
		(capture, bundle)
	}

	/// The checkout at `dest` is `before` rebuilt: `.env` included,
	/// `build/` not.
	fn assert_rebuilt(&self, dest: &Path, before: &Checkout) {
		let expected = Checkout { build: false, ..before.clone() };
		assert_eq!(self.checkout(dest), expected);
		assert!(!self.home.join(JOB_DIR).join("t").exists(), "the job directory stayed behind");
		assert_eq!(self.git(&self.home, &["config", "--global", "user.name"]), "Ada");
	}
}

/// Writes `bytes` to `path`, making its directories.
fn write(path: &Path, bytes: &[u8]) {
	std::fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
	std::fs::write(path, bytes).expect("written");
}

/// A tab of `checkouts` without panes or conversations.
const fn tab(checkouts: Vec<Sent>) -> Manifest {
	Manifest {
		checkouts,
		primary: 0,
		github: false,
		panes: Vec::new(),
		conversations: Vec::new(),
		sign_ins: false,
		discover: None,
	}
}

#[test]
fn a_thin_bundle_rebuilds_the_checkout_from_the_remote() {
	let lab = Lab::new("thin");
	let before = lab.checkout(&lab.work);
	assert!(before.env.is_some() && before.build);
	let (capture, bundle) = lab.capture(&before);
	assert_eq!(capture.checkout.name, "thin");
	assert_eq!(capture.checkout.dir, "~/thin");
	assert_eq!(capture.checkout.remote.as_ref().map(|r| r.name.as_str()), Some("origin"));
	assert_eq!(capture.checkout.merge.as_deref(), Some("refs/heads/main"));
	lab.one(&capture.checkout, &bundle);
	assert_eq!(lab.apply(), Some(0));
	let dest = lab.home.join("thin");
	lab.assert_rebuilt(&dest, &before);
	// The history came from the remote, not the bundle.
	assert_eq!(
		lab.git(&dest, &["rev-parse", "origin/main"]),
		lab.git(&lab.remote, &["rev-parse", "main"])
	);
}

#[test]
fn a_nested_destination_rebuilds_at_the_requested_path_and_reports_it() {
	let lab = Lab::new("nested");
	let before = lab.checkout(&lab.work);
	let (mut capture, bundle) = lab.capture(&before);
	capture.checkout.dir = String::from("~/work/pi");
	lab.one(&capture.checkout, &bundle);
	let output = lab.tern(&["cloud", "apply", &format!("{JOB_DIR}/t")]);
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	let dest = lab.home.join("work/pi");
	assert!(
		String::from_utf8_lossy(&output.stdout)
			.contains(&format!("tern cloud: ready in {}", dest.display()))
	);
	lab.assert_rebuilt(&dest, &before);
	assert!(!lab.home.join("nested").exists());
}

#[test]
fn invalid_destinations_fail_without_touching_the_checkout_or_bundle() {
	let lab = Lab::new("invalid");
	let before = lab.checkout(&lab.work);
	let (mut capture, bundle) = lab.capture(&before);
	for dir in ["~/../escaped", "/tmp/cloud-checkout", "work/pi", "~/work//pi"] {
		capture.checkout.dir = dir.into();
		let job = lab.one(&capture.checkout, &bundle);
		assert_eq!(lab.apply(), Some(1), "{dir}");
		assert!(job.join(BUNDLE).exists());
		assert!(!lab.home.join("invalid").exists());
		assert_eq!(lab.checkout(&lab.work), before);
	}
}

#[test]
fn an_existing_destination_is_preserved() {
	let lab = Lab::new("existing");
	let before = lab.checkout(&lab.work);
	let (capture, bundle) = lab.capture(&before);
	let dest = lab.home.join("existing");
	write(&dest.join("keep.txt"), b"untouched");
	lab.one(&capture.checkout, &bundle);
	assert_eq!(lab.apply(), Some(1));
	assert_eq!(std::fs::read(dest.join("keep.txt")).unwrap(), b"untouched");
	assert!(!dest.join(".git").exists());
}

#[test]
fn a_missing_remote_asks_for_the_history_and_the_full_bundle_rebuilds_it() {
	let lab = Lab::new("fallback");
	let before = lab.checkout(&lab.work);
	let (mut capture, bundle) = lab.capture(&before);
	let missing = lab
		.home
		.join("missing.git")
		.to_str()
		.expect("utf-8")
		.to_owned();
	let mut checkout = capture.checkout.clone();
	checkout
		.remote
		.as_mut()
		.expect("a remote")
		.url
		.clone_from(&missing);
	lab.one(&checkout, &bundle);
	assert_eq!(lab.apply(), Some(i32::from(NEEDS_HISTORY)));
	let dest = lab.home.join("fallback");
	assert!(!dest.exists(), "a failed clone stayed behind");

	let bundle = capture.bundle(true).expect("full bundle");
	assert!(capture.checkout.full);
	let mut checkout = capture.checkout.clone();
	checkout.remote.as_mut().expect("a remote").url = missing;
	lab.one(&checkout, &bundle);
	assert_eq!(lab.apply(), Some(0));
	lab.assert_rebuilt(&dest, &before);
}

/// A build service on the loopback publishing `bytes` as omp `version`:
/// `GET /api/products/omp/versions/{version}/{target}` and the file. Its
/// base URL.
fn publish_omp(version: &str, bytes: Vec<u8>) -> String {
	let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
	let base = format!("http://{}", listener.local_addr().expect("addr"));
	let sha256 = stencil_encoding::hex::encode(&Sha256::digest(&bytes));
	let answer = format!(
		r#"{{"build":{{"id":"20261011-000000-abcdef0","product":"omp","version":"{version}","channel":"stable"}},"file":{{"name":"omp","size":{},"sha256":"{sha256}"}},"download":"{base}/files/omp"}}"#,
		bytes.len()
	);
	let route = format!("/api/products/omp/versions/{version}/{}", tern::service::target());
	stencil_thread::Builder::new("fake-omp-server", stencil_thread::Qos::User)
		.spawn(move || {
			for mut stream in listener.incoming().flatten() {
				let mut reader = BufReader::new(&stream);
				let (mut line, mut head) = (String::new(), String::new());
				while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
					head.push_str(&line);
					line.clear();
				}
				let target = head.split_whitespace().nth(1).unwrap_or_default();
				let path = target.split_once('?').map_or(target, |(p, _)| p);
				let (status, body) = if path == route {
					(200, answer.as_bytes().to_vec())
				} else if path == "/files/omp" {
					(200, bytes.clone())
				} else {
					(404, br#"{"error":"no_build"}"#.to_vec())
				};
				let head = format!(
					"HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
					body.len()
				);
				let _ = stream.write_all(head.as_bytes());
				let _ = stream.write_all(&body);
			}
		})
		.expect("spawn");
	base
}

#[test]
fn a_tab_with_two_checkouts_and_two_conversations_lands_whole() {
	let lab = Lab::new("pi");
	let before = lab.checkout(&lab.work);
	let (mut pi, pi_bundle) = lab.capture(&before);
	pi.checkout.bundle = bundle_name(0);
	// A second checkout without a remote: its bundle carries everything.
	let web = lab.work.with_file_name("web");
	lab.git(web.parent().expect("a parent"), &["init", "--quiet", "--initial-branch=main", "web"]);
	write(&web.join("index.html"), b"<h1>web</h1>\n");
	lab.git(&web, &["add", "--all"]);
	lab.git(&web, &[
		"-c",
		"user.name=Ada",
		"-c",
		"user.email=ada@example.com",
		"commit",
		"-qm",
		"one",
	]);
	let mut web_capture = Capture::new(&web, &[], GitConfig::default()).expect("capture web");
	let web_bundle = web_capture.bundle(false).expect("bundle web");
	assert!(web_capture.checkout.full);
	web_capture.checkout.bundle = bundle_name(1);

	// The omp that packed the conversations: it logs its arguments and,
	// asked to unpack, makes a session file and prints its path.
	let bin = lab.home.join("bin");
	let log = lab.home.join("omp-argv");
	let sessions = lab.home.join(".omp/agent/sessions");
	let script = format!(
		"#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\nif [ \"$1 $2\" = 'session unpack' ]; then \
		 mkdir -p '{sessions}'; f='{sessions}/'$(basename \"$3\" .tar).jsonl; : > \"$f\"; echo \
		 \"$f\"; fi\n",
		log = log.display(),
		sessions = sessions.display(),
	);
	write(&bin.join("omp"), script.as_bytes());
	std::fs::set_permissions(bin.join("omp"), std::fs::Permissions::from_mode(0o755))
		.expect("chmod");
	let base = publish_omp("18.9.4", script.into_bytes());

	let stuff = lab.home.join("stuff");
	write(&stuff.join("a.tar"), b"conversation a");
	write(&stuff.join("b.tar"), b"conversation b");
	write(&stuff.join(SIGN_INS), br#"{"version":1,"credentials":{}}"#);
	let conversation = |pane: &str, index| Conversation {
		pane:        String::from(pane),
		archive:     archive_name(index),
		omp_version: String::from("18.9.4"),
	};
	let manifest = Manifest {
		checkouts:     vec![pi.checkout.clone(), web_capture.checkout.clone()],
		primary:       0,
		github:        false,
		panes:         vec![
			Pane { key: String::from("0"), dir: String::from("~/pi/src") },
			Pane { key: String::from("1"), dir: String::from("~/web") },
			Pane { key: String::from("2"), dir: String::from("~/notes") },
		],
		conversations: vec![conversation("0", 0), conversation("1", 1)],
		sign_ins:      true,
		discover:      None,
	};
	let (a, b) = (archive_name(0), archive_name(1));
	let (pi_name, web_name) = (bundle_name(0), bundle_name(1));
	let (a_tar, b_tar, sign_ins) = (stuff.join("a.tar"), stuff.join("b.tar"), stuff.join(SIGN_INS));
	let job = lab.job(&manifest, &[
		(pi_name.as_str(), pi_bundle.as_path()),
		(web_name.as_str(), web_bundle.as_path()),
		(a.as_str(), a_tar.as_path()),
		(b.as_str(), b_tar.as_path()),
		(SIGN_INS, sign_ins.as_path()),
	]);
	let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
	let config = lab.home.join(".config/tern");
	let output = Command::new(checkout::tern())
		.args(["cloud", "apply", &format!("{JOB_DIR}/t")])
		.current_dir(&lab.home)
		.envs(lab.env())
		.env("PATH", path)
		.env("SHELL", "/bin/sh")
		.env("TERN_BUILD_URL", &base)
		.env("TERN_CONFIG_DIR", &config)
		.output()
		.expect("tern runs");
	assert!(
		output.status.success(),
		"tern cloud apply:\n{}{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);

	// Both checkouts.
	lab.assert_rebuilt(&lab.home.join("pi"), &before);
	assert_eq!(std::fs::read(lab.home.join("web/index.html")).expect("web"), b"<h1>web</h1>\n");
	assert!(!job.exists(), "the job directory stayed behind");
	// omp 18.9.4 installed exactly, as the managed omp (none was).
	let omp = config.join("omp");
	assert_eq!(
		std::fs::read_link(omp.join("bin/omp")).expect("bin/omp"),
		Path::new("../versions/18.9.4")
	);
	// Sign-ins in, then each conversation in its pane's folder.
	let argv = std::fs::read_to_string(&log).expect("omp ran");
	let pane_dir = |dir: &str| lab.home.join(dir).canonicalize().expect("pane dir");
	assert_eq!(argv.lines().collect::<Vec<_>>(), [
		format!("auth import {}", job.join(SIGN_INS).display()),
		format!("session unpack {} --cwd {}", job.join(&a).display(), pane_dir("pi/src").display()),
		format!("session unpack {} --cwd {}", job.join(&b).display(), pane_dir("web").display()),
	]);
	// Where everything landed, for the window.
	let landed: Landed =
		serde_json::from_slice(&std::fs::read(lab.home.join(SENT)).expect("sent.json"))
			.expect("json");
	let names: Vec<&str> = landed.checkouts.iter().map(|c| c.name.as_str()).collect();
	assert_eq!(names, ["pi", "web"]);
	let first = sessions.join("conversation-0.jsonl").display().to_string();
	assert_eq!(landed.panes["0"].session_file.as_deref(), Some(first.as_str()));
	assert_eq!(landed.panes["0"].typed.as_deref(), Some(format!("omp --resume '{first}'").as_str()));
	let second = sessions.join("conversation-1.jsonl").display().to_string();
	assert_eq!(landed.panes["1"].session_file.as_deref(), Some(second.as_str()));
	assert_eq!(landed.panes["2"].session_file, None);
	assert_eq!(Path::new(&landed.panes["2"].cwd), pane_dir("notes"));
}

/// A provider on the loopback that nobody should call, with the relay setting
/// off in `config`.
fn unreached_provider(config: &Path) -> (TcpListener, Provider) {
	std::fs::write(config.join("settings.json"), r#"{"relay":false}"#).expect("settings");
	use_settings(config);
	let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
	listener.set_nonblocking(true).expect("nonblocking");
	let api = format!("http://{}", listener.local_addr().expect("address"));
	let provider = Provider {
		client:             stencil_e2b::Client::new(stencil_e2b::Config {
			api:     api.clone(),
			sandbox: stencil_e2b::Sandboxes::Base(api.clone()),
			auth:    stencil_e2b::Auth::ApiKey(String::from("key")),
			timeout: Duration::from_secs(5),
		}),
		template:           String::from("tern"),
		keepalive_api:      api.clone(),
		id:                 ProviderId::SelfHosted { api },
		pause_after_min:    15,
		environment_auth:   None,
		rebuild_after_days: 7,
	};
	(listener, provider)
}

/// The first failure `poll` reports.
fn failure(mut poll: impl FnMut() -> Option<String>) -> String {
	let deadline = Instant::now() + Duration::from_secs(30);
	loop {
		if let Some(why) = poll() {
			return why;
		}
		assert!(Instant::now() < deadline, "the job never ended");
		std::thread::sleep(Duration::from_millis(20));
	}
}

/// With the relay setting off, Send to cloud is refused before its provider
/// hears anything.
#[test]
fn sending_a_tab_to_cloud_is_refused_before_any_provider_call_while_the_relay_is_off() {
	let config = tempfile::tempdir().expect("tmp");
	let (listener, provider) = unreached_provider(config.path());
	let job = job::Job::start(
		job::Order {
			plan: Plan {
				name:     None,
				color:    None,
				limits:   Limits::default(),
				layout:   Layout::Pane(0),
				focus:    0,
				roots:    Vec::new(),
				panes:    Vec::new(),
				programs: Default::default(),
			},
			provider,
			picked: None,
			include: Vec::new(),
			github: false,
			sign_ins: false,
			git: GitConfig::default(),
			local: Client::replaying(0),
			mode: job::Mode::Send,
		},
		stencil_thread::Wake::Noop,
	)
	.expect("starts");
	let why = failure(|| {
		job.poll().into_iter().find_map(|event| match event {
			job::Event::Failed(why) => Some(why),
			_ => None,
		})
	});
	assert!(why.contains("reached through Stencil's relay"), "{why}");
	assert!(listener.accept().is_err(), "the provider was never called");
}

/// With the relay setting off, a cloud machine is not resumed: its provider
/// hears nothing.
#[test]
fn bringing_a_cloud_tab_back_is_refused_before_any_provider_call_while_the_relay_is_off() {
	let config = tempfile::tempdir().expect("tmp");
	let (listener, provider) = unreached_provider(config.path());
	let job = back::Job::start(
		back::Order {
			machine: Machine {
				provider:  provider.id.clone(),
				sandbox:   String::from("sandbox"),
				host:      String::from("host"),
				name:      String::from("project"),
				checkouts: Vec::new(),
				tab:       SentTab {
					name:   None,
					color:  None,
					layout: Layout::Pane(0),
					focus:  0,
					panes:  Vec::new(),
				},
			},
			provider,
			panes: Vec::new(),
			git: GitConfig::default(),
			include: Vec::new(),
		},
		stencil_thread::Wake::Noop,
	)
	.expect("starts");
	let why = failure(|| {
		job.poll().into_iter().find_map(|event| match event {
			back::Event::Failed(why) => Some(why),
			_ => None,
		})
	});
	assert!(why.contains("reached through Stencil's relay"), "{why}");
	assert!(listener.accept().is_err(), "the provider was never called");
}
