//! The managers (omp, ovnfs, ABKit) against a build service on the loopback.

use std::{
	collections::HashMap,
	io::{BufRead as _, BufReader, Write as _},
	net::TcpListener,
	os::unix::fs::{PermissionsExt as _, symlink},
	sync::Arc,
};

use parking_lot::Mutex;

use super::{global::Linked, *};
use crate::omp::version_in;

/// What each path of a [`Stub`] answers: a status and a body.
type Routes = Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>;

/// A build service on the loopback: each path (without its query) answers
/// with a status and a body; every request's path and query is logged.
/// Every build it answers is signed with the test key, as answered, until
/// [`Stub::signing`] says otherwise.
struct Stub {
	/// `http://127.0.0.1:<port>`.
	base:    String,
	/// What each path answers.
	routes:  Routes,
	/// The paths asked for, with their queries.
	asked:   Arc<Mutex<Vec<String>>>,
	/// Builds answered from now on get a signed manifest.
	signing: std::sync::atomic::AtomicBool,
}

impl Stub {
	fn start() -> Self {
		let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
		let base = format!("http://{}", listener.local_addr().expect("addr"));
		let routes: Routes = Arc::default();
		let asked: Arc<Mutex<Vec<String>>> = Arc::default();
		let (served, log) = (Arc::clone(&routes), Arc::clone(&asked));
		stencil_thread::Builder::new("fake-omp-server", stencil_thread::Qos::User)
			.spawn(move || {
				for mut stream in listener.incoming().flatten() {
					let mut reader = BufReader::new(&stream);
					let (mut line, mut head) = (String::new(), String::new());
					while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
						head.push_str(&line);
						line.clear();
					}
					let target = head
						.split_whitespace()
						.nth(1)
						.unwrap_or_default()
						.to_owned();
					log.lock().push(target.clone());
					let path = target.split_once('?').map_or(target.as_str(), |(p, _)| p);
					let (status, body) = served
						.lock()
						.get(path)
						.cloned()
						.unwrap_or_else(|| (404, br#"{"error":"not_found"}"#.to_vec()));
					let head = format!(
						"HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
						body.len()
					);
					let _ = stream.write_all(head.as_bytes());
					let _ = stream.write_all(&body);
				}
			})
			.expect("spawn");
		Self { base, routes, asked, signing: true.into() }
	}

	/// Answers `path` with `status` and `body`; a build answered (`200` from
	/// `/api/products/{product}/…/{target}`) is signed as it says, unless
	/// [`Stub::signing`] is off.
	fn route(&self, path: &str, status: u16, body: Vec<u8>) {
		let segments: Vec<&str> = path.split('/').collect();
		if let ["", "api", "products", product, .., target] = segments[..]
			&& status == 200
			&& self.signing.load(std::sync::atomic::Ordering::SeqCst)
		{
			let answer: serde_json::Value = serde_json::from_slice(&body).expect("an answer");
			let (version, file) = (&answer["build"]["version"], &answer["file"]);
			let version = version.as_str().expect("version");
			let manifest = crate::signed::tests::manifest(product, version, "stable", &[(
				file["name"].as_str().expect("name"),
				target,
				file["size"].as_u64().expect("size"),
				file["sha256"].as_str().expect("sha256"),
			)]);
			self.sign(product, version, &manifest, &crate::signed::tests::sign(&manifest));
		}
		self.routes.lock().insert(path.to_owned(), (status, body));
	}

	/// Whether builds answered from now on get a signed manifest.
	fn signing(&self, on: bool) {
		self.signing.store(on, std::sync::atomic::Ordering::SeqCst);
	}

	/// Serves `manifest` and `signature` as `product` `version`'s.
	fn sign(&self, product: &str, version: &str, manifest: &[u8], signature: &[u8]) {
		let path = format!("/web/{product}/{version}/{product}-build-manifest.txt");
		let mut routes = self.routes.lock();
		routes.insert(format!("{path}.sig"), (200, signature.to_vec()));
		routes.insert(path, (200, manifest.to_vec()));
	}

	/// How many requests asked for `path`.
	fn count(&self, path: &str) -> usize {
		self
			.asked
			.lock()
			.iter()
			.filter(|p| p.split('?').next() == Some(path))
			.count()
	}

	/// `latest` answering `version` with `bytes` at `/files/omp`, and
	/// `patch` (its bytes, the SHA-256 claimed for them, the SHA-256 of its
	/// base) at `/patches/p`.
	fn publish(&self, version: &str, bytes: &[u8], patch: Option<(&[u8], &str, &str)>) {
		let base = &self.base;
		let patch_json = patch.map_or_default(|(patch, sha256, from)| {
			format!(
				r#","patch":{{"format":"file","from":"20261001-000000-0000000","from_sha256":"{from}","size":{},"sha256":"{sha256}","url":"{base}/patches/p"}}"#,
				patch.len()
			)
		});
		self.route(
			&latest_path(),
			200,
			answer(version, bytes, &format!("{base}/files/omp"), &patch_json),
		);
		self.route("/files/omp", 200, bytes.to_vec());
		if let Some((patch, ..)) = patch {
			self.route("/patches/p", 200, patch.to_vec());
		}
	}

	/// `versions/{version}` answering `bytes` at `/files/<version>`.
	fn publish_version(&self, version: &str, bytes: &[u8]) {
		let file = format!("/files/{version}");
		let download = format!("{}{file}", self.base);
		self.route(&version_path(version), 200, answer(version, bytes, &download, ""));
		self.route(&file, 200, bytes.to_vec());
	}

	/// `latest` answering `version` with `bytes` at `/files/omp`, its
	/// patch not stored yet (`patch_pending`).
	fn publish_pending(&self, version: &str, bytes: &[u8]) {
		self.publish(version, bytes, None);
		let mut routes = self.routes.lock();
		let latest = routes.get_mut(&latest_path()).expect("latest");
		latest.1.pop();
		latest.1.extend_from_slice(br#","patch_pending":true}"#);
	}
}

/// The `latest` route for this build's target.
fn latest_path() -> String {
	format!("/api/products/omp/latest/{}", service::target())
}

/// The `versions/{version}` route for this build's target.
fn version_path(version: &str) -> String {
	format!("/api/products/omp/versions/{version}/{}", service::target())
}

/// The build service's answer for omp `version`, `bytes` at `download`,
/// `extra` (JSON members, each after a comma) added.
fn answer(version: &str, bytes: &[u8], download: &str, extra: &str) -> Vec<u8> {
	format!(
		r#"{{"build":{{"id":"20261009-000000-abcdef0","product":"omp","version":"{version}","channel":"stable"}},"file":{{"name":"omp-darwin-arm64","size":{},"sha256":"{}"}},"download":"{download}"{extra}}}"#,
		bytes.len(),
		sha(bytes)
	)
	.into_bytes()
}

fn sha(bytes: &[u8]) -> String {
	hex::encode(&Sha256::digest(bytes))
}

/// Nothing outside the root: no links, no other omp, nothing running.
const NOWHERE: Outside = Outside {
	link:    |_, _| Linked::default(),
	unlink:  |_, _| {},
	survey:  |_| None,
	running: || Box::new(|_| false),
	on_path: |_| Some(false),
	version: |_, _| None,
};

/// An executable's bytes, `size` of them seeded by `seed`.
fn build(seed: u8, size: usize) -> Vec<u8> {
	(0..size)
		.map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i / 97) as u8)
		.collect()
}

/// A temporary root Tern manages.
fn managed() -> (tempfile::TempDir, Root) {
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&OMP, tmp.path().join("omp"), tmp.path());
	root.update(|state| state.managed = true).expect("state");
	(tmp, root)
}

/// One check of `root` against `stub`.
fn check_once(root: &Root, stub: &Stub) -> Result<(), String> {
	check(root, &stub.base, NOWHERE, true, &mut |_| {}, &mut None)
}

#[test]
fn a_first_install_lays_out_the_root_as_omp_expects() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let bytes = build(1, 4096);
	stub.publish("18.9.0", &bytes, None);
	check_once(&root, &stub).expect("check");
	assert_eq!(
		fs::read_to_string(root.dir().join("manager.json")).expect("manager.json"),
		r#"{"manager":"tern","name":"Tern"}"#
	);
	let file = root.dir().join("versions/18.9.0");
	assert_eq!(fs::read(&file).expect("version"), bytes);
	assert_eq!(fs::metadata(&file).expect("meta").permissions().mode() & 0o777, 0o755);
	assert_eq!(
		fs::read_link(root.dir().join("bin/omp")).expect("link"),
		Path::new("../versions/18.9.0")
	);
	assert_eq!(fs::read(root.current()).expect("bin/omp"), bytes);
	// What omp reads to know Tern manages it: manager.json two folders above
	// the real path.
	let real = fs::canonicalize(root.current()).expect("real");
	assert!(
		real
			.parent()
			.and_then(Path::parent)
			.expect("up")
			.join("manager.json")
			.is_file()
	);
	let state = root.load();
	assert_eq!(
		state.installed,
		Some(Installed {
			version: String::from("18.9.0"),
			sha256:  sha(&bytes),
			via:     Some(Via::Download),
		})
	);
	assert!(!state.no_build && state.checked > 0);
	// The check is public and stable, and names nothing installed yet.
	let asked = stub.asked.lock().clone();
	assert_eq!(asked[0], format!("{}?channel=stable", latest_path()));
	// Asked again with nothing newer: nothing is downloaded.
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/omp"), 1);
	assert_eq!(
		stub
			.asked
			.lock()
			.iter()
			.rev()
			.find(|p| p.starts_with("/api/"))
			.cloned(),
		Some(format!("{}?channel=stable&from_version=18.9.0", latest_path()))
	);
}

#[test]
fn a_version_with_build_metadata_is_named_intact() {
	// Unencoded, the build service would read the `+` as a space and find no
	// build to patch from.
	let stub = Stub::start();
	stub.publish("18.9.1", &build(1, 64), None);
	latest(&OMP, &stub.base, service::target(), Some("18.9.0+b5")).expect("latest");
	assert_eq!(
		stub.asked.lock().last().cloned(),
		Some(format!("{}?channel=stable&from_version=18.9.0%2Bb5", latest_path()))
	);
}

#[test]
fn an_update_comes_from_its_patch_when_the_installed_build_is_its_base() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let (old, new) = (build(1, 64 * 1024), build(2, 64 * 1024));
	stub.publish("18.9.0", &old, None);
	check_once(&root, &stub).expect("install");
	let mut patch = Vec::new();
	stencil_hpatch::diff(&old, &new, &mut patch).expect("diff");
	stub.publish("18.10.0", &new, Some((&patch, &sha(&patch), &sha(&old))));
	check_once(&root, &stub).expect("update");
	assert_eq!(stub.count("/patches/p"), 1);
	assert_eq!(stub.count("/files/omp"), 1, "only the first install downloaded the file");
	assert_eq!(fs::read(root.current()).expect("bin/omp"), new);
	assert_eq!(fs::read(root.dir().join("versions/18.9.0")).expect("old"), old, "kept as it was");
	let installed = root.load().installed.expect("installed");
	assert_eq!(
		(installed.version.as_str(), installed.via),
		("18.10.0", Some(Via::Patch { from: None }))
	);
	let left: Vec<String> = fs::read_dir(root.dir().join("versions"))
		.expect("versions")
		.map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
		.filter(|name| name.starts_with('.'))
		.collect();
	assert!(left.is_empty(), "staged files left: {left:?}");
}

#[test]
fn a_patch_that_fails_falls_back_to_the_whole_file() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let (old, new) = (build(1, 32 * 1024), build(2, 32 * 1024));
	stub.publish("18.9.0", &old, None);
	check_once(&root, &stub).expect("install");
	let mut patch = Vec::new();
	stencil_hpatch::diff(&old, &new, &mut patch).expect("diff");
	// A patch whose bytes aren't what the answer claims.
	stub.publish("18.10.0", &new, Some((&patch, &"0".repeat(64), &sha(&old))));
	check_once(&root, &stub).expect("update");
	assert_eq!((stub.count("/patches/p"), stub.count("/files/omp")), (1, 2));
	assert_eq!(fs::read(root.current()).expect("bin/omp"), new);
	// A patch made for another base is never downloaded.
	let newer = build(3, 32 * 1024);
	stub.publish("18.11.0", &newer, Some((&patch, &sha(&patch), &"1".repeat(64))));
	check_once(&root, &stub).expect("update");
	assert_eq!((stub.count("/patches/p"), stub.count("/files/omp")), (1, 3));
	assert_eq!(fs::read(root.current()).expect("bin/omp"), newer);
	// A damaged patch that matches its checksum: the result doesn't match
	// the file's, so the whole file comes.
	let newest = build(4, 32 * 1024);
	let junk = build(9, 300);
	stub.publish("18.12.0", &newest, Some((&junk, &sha(&junk), &sha(&newer))));
	check_once(&root, &stub).expect("update");
	assert_eq!((stub.count("/patches/p"), stub.count("/files/omp")), (2, 4));
	assert_eq!(fs::read(root.current()).expect("bin/omp"), newest);
}

#[test]
fn a_corrupt_download_is_refused_and_the_installed_build_stays() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let old = build(1, 8192);
	stub.publish("18.9.0", &old, None);
	check_once(&root, &stub).expect("install");
	let new = build(2, 8192);
	stub.publish("18.10.0", &new, None);
	let mut damaged = new.clone();
	damaged[100] ^= 0xff;
	stub.route("/files/omp", 200, damaged);
	assert!(check_once(&root, &stub).is_err());
	assert_eq!(fs::read(root.current()).expect("bin/omp"), old);
	assert!(!root.dir().join("versions/18.10.0").exists());
	assert_eq!(root.load().installed.map(|i| i.version).as_deref(), Some("18.9.0"));
	// Short, too.
	stub.route("/files/omp", 200, new[..4000].to_vec());
	assert!(check_once(&root, &stub).is_err());
	assert_eq!(fs::read(root.current()).expect("bin/omp"), old);
}

#[test]
fn an_older_build_is_never_installed() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let bytes = build(1, 2048);
	stub.publish("18.10.0", &bytes, None);
	stub.publish_version("18.10.0", &bytes);
	check_once(&root, &stub).expect("install");
	for older in ["18.9.9", "18.10.0-rc.1", "18.10.0"] {
		stub.publish(older, &build(2, 2048), None);
		check_once(&root, &stub).expect("check");
		assert_eq!(fs::read(root.current()).expect("bin/omp"), bytes, "{older}");
	}
	assert_eq!(stub.count("/files/omp"), 1);
	assert_eq!(root.load().installed.map(|i| i.version).as_deref(), Some("18.10.0"));
}

#[test]
fn a_yanked_build_gives_way_to_the_newest_even_when_older() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	stub.publish("99.99.99", &build(1, 2048), None);
	check_once(&root, &stub).expect("install");

	// The build service took 99.99.99 back: `versions/99.99.99` is gone.
	let current = build(2, 2048);
	stub.publish("19.4.10", &current, None);
	check_once(&root, &stub).expect("replace");
	assert_eq!(fs::read(root.current()).expect("bin/omp"), current);
	assert_eq!(root.load().installed.map(|i| i.version).as_deref(), Some("19.4.10"));
	assert_eq!(stub.count(&version_path("99.99.99")), 1);

	// Once it runs the newest, checks ask about nothing else.
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count(&version_path("99.99.99")), 1);
	assert_eq!(stub.count(&version_path("19.4.10")), 0);
}

/// A Tern stuck on the forged 99.99.99, installed by Tern 0.9.50 (its
/// state as that wrote it) and taken back by the build service, gets the
/// newest signed build on its next check, though it is older; an unsigned
/// newest never replaces it.
#[test]
fn a_yanked_build_from_an_old_state_gives_way_to_the_signed_newest() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let forged = build(1, 2048);
	stub.publish("99.99.99", &forged, None);
	check_once(&root, &stub).expect("install");
	let old = format!(
		r#"{{"managed":true,"checked":1,"installed":{{"version":"99.99.99","sha256":"{}","via":{{"how":"download"}}}},"link":{:?}}}"#,
		sha(&forged),
		root.current()
	);
	fs::write(root.dir().join("state.json"), old).expect("old state");

	let current = build(2, 2048);
	stub.signing(false);
	stub.publish("19.4.10", &current, None);
	assert!(check_once(&root, &stub).is_err(), "an unsigned build is no replacement");
	assert_eq!(fs::read(root.current()).expect("bin/omp"), forged);
	stub.signing(true);
	stub.publish("19.4.10", &current, None);
	check_once(&root, &stub).expect("replace");
	assert_eq!(fs::read(root.current()).expect("bin/omp"), current);
	assert_eq!(root.load().installed.map(|i| i.version).as_deref(), Some("19.4.10"));
}

#[test]
fn a_build_without_a_signed_manifest_is_never_installed() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	stub.signing(false);
	stub.publish("19.5.0", &build(1, 2048), None);
	assert!(check_once(&root, &stub).is_err());
	assert_eq!(stub.count("/files/omp"), 0);
	assert!(!root.current().exists());
	assert_eq!(root.load().installed, None);
}

/// The size and SHA-256 come from the signed manifest, never the answer:
/// a file that matches only the answer is refused, one that matches the
/// manifest is installed whatever the answer claims.
#[test]
fn the_signed_manifest_says_what_the_file_is() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let (real, forged) = (build(1, 2048), build(2, 2048));
	stub.publish("19.5.0", &real, None);
	// The answer and the file swapped for another; the signed manifest kept.
	stub.signing(false);
	stub.publish("19.5.0", &forged, None);
	assert!(check_once(&root, &stub).is_err());
	assert!(!root.dir().join("versions/19.5.0").exists());
	// The file served is the signed one, whatever the answer says.
	stub.route("/files/omp", 200, real.clone());
	check_once(&root, &stub).expect("install");
	assert_eq!(fs::read(root.current()).expect("bin/omp"), real);
	assert_eq!(root.load().installed.map(|i| i.sha256), Some(sha(&real)));
}

#[test]
fn a_manifest_that_isnt_this_builds_is_refused() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let bytes = build(1, 2048);
	let target = service::target();
	let line = |product: &str, version: &str, channel: &str, target: &str| {
		crate::signed::tests::manifest(product, version, channel, &[(
			"omp-darwin-arm64",
			target,
			bytes.len() as u64,
			&sha(&bytes),
		)])
	};
	let signed = line("omp", "19.5.0", "stable", target);
	let mut tampered = signed.clone();
	*tampered.last_mut().expect("bytes") = b' ';
	tampered.push(b'\n');
	let cases = [
		("changed after signing", tampered, crate::signed::tests::sign(&signed)),
		("another version's, replayed", line("omp", "19.4.10", "stable", target), Vec::new()),
		("another product's", line("ovnfs", "19.5.0", "stable", target), Vec::new()),
		("a canary build's", line("omp", "19.5.0", "canary", target), Vec::new()),
		("another target's", line("omp", "19.5.0", "stable", "web-wasm32"), Vec::new()),
	];
	for (case, manifest, signature) in cases {
		stub.publish("19.5.0", &bytes, None);
		let signature = if signature.is_empty() {
			crate::signed::tests::sign(&manifest)
		} else {
			signature
		};
		stub.sign("omp", "19.5.0", &manifest, &signature);
		assert!(check_once(&root, &stub).is_err(), "{case}");
		assert!(!root.current().exists(), "{case}");
	}
	assert_eq!(stub.count("/files/omp"), 0);
	stub.publish("19.5.0", &bytes, None);
	check_once(&root, &stub).expect("signed as it is");
}

/// A version asked for by name from before omp's signing floor installs
/// without a signed manifest; from the floor on it needs one.
#[test]
fn a_pinned_version_needs_a_signature_from_the_floor_on() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	stub.signing(false);
	stub.publish_version("0.0.1", &build(1, 1024));
	assert!(!crate::signed::required("0.0.1", OMP.floor));
	pin(&root, &stub.base, service::target(), "0.0.1", &|_| false).expect("from before the floor");
	stub.publish_version(OMP.floor, &build(2, 1024));
	assert!(pin(&root, &stub.base, service::target(), OMP.floor, &|_| false).is_err());
	assert!(!root.dir().join("versions").join(OMP.floor).exists());
	stub.signing(true);
	stub.publish_version(OMP.floor, &build(2, 1024));
	pin(&root, &stub.base, service::target(), OMP.floor, &|_| false).expect("signed");
	// Below the floor too, a manifest there must be the version's own: here
	// the floor version's, replayed.
	let bytes = build(3, 1024);
	stub.publish_version("0.0.2", &bytes);
	let replay = crate::signed::tests::listing(
		"omp",
		OMP.floor,
		"omp-darwin-arm64",
		service::target(),
		&bytes,
	);
	stub.sign("omp", "0.0.2", &replay, &crate::signed::tests::sign(&replay));
	assert!(pin(&root, &stub.base, service::target(), "0.0.2", &|_| false).is_err());
}

#[test]
fn a_pinned_version_installs_beside_the_managed_one_without_moving_bin() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let newest = build(1, 2048);
	stub.publish("18.10.0", &newest, None);
	check_once(&root, &stub).expect("install");
	let pinned = build(2, 1024);
	stub.publish_version("18.9.4", &pinned);
	let file = pin(&root, &stub.base, service::target(), "18.9.4", &|_| false).expect("pin");
	assert_eq!(file, root.dir().join("versions/18.9.4"));
	assert_eq!(fs::read(&file).expect("pinned"), pinned);
	assert_eq!(fs::metadata(&file).expect("meta").permissions().mode() & 0o777, 0o755);
	assert_eq!(fs::read_link(root.current()).expect("link"), Path::new("../versions/18.10.0"));
	assert_eq!(root.load().installed.map(|i| i.version).as_deref(), Some("18.10.0"));
	// Pinned again: the checked copy is there, nothing is downloaded.
	pin(&root, &stub.base, service::target(), "18.9.4", &|_| false).expect("again");
	assert_eq!(stub.count("/files/18.9.4"), 1);
}

#[test]
fn a_pinned_version_becomes_bin_omp_where_nothing_is_managed() {
	let stub = Stub::start();
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&OMP, tmp.path().join("omp"), tmp.path());
	let pinned = build(3, 1536);
	stub.publish_version("18.9.4", &pinned);
	let file = pin(&root, &stub.base, service::target(), "18.9.4", &|_| false).expect("pin");
	assert_eq!(fs::read(root.current()).expect("bin/omp"), pinned);
	assert_eq!(fs::canonicalize(root.current()).ok(), fs::canonicalize(&file).ok());
	assert!(root.dir().join("manager.json").is_file());
	let state = root.load();
	assert!(state.managed);
	assert_eq!(
		state.installed,
		Some(Installed {
			version: String::from("18.9.4"),
			sha256:  sha(&pinned),
			via:     Some(Via::Download),
		})
	);
	assert_eq!(stub.count(&version_path("18.9.4")), 1);
	assert_eq!(stub.count(&latest_path()), 0);
}

#[test]
fn a_pinned_version_without_a_build_fails_and_changes_nothing() {
	let stub = Stub::start();
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&OMP, tmp.path().join("omp"), tmp.path());
	let error =
		pin(&root, &stub.base, service::target(), "18.9.4", &|_| false).expect_err("no build");
	assert!(error.contains("18.9.4"), "{error}");
	assert!(!root.current().exists());
	assert_eq!(root.load(), State::default());
	assert!(pin(&root, &stub.base, service::target(), "../18", &|_| false).is_err());
}

#[test]
fn versions_order_as_semver_does() {
	use Ordering::{Equal, Greater, Less};
	for (a, b, order) in [
		("18.10.0", "18.9.9", Greater),
		("18.9.0", "18.9", Equal),
		("1.0.0", "1.0.0-rc.1", Greater),
		("1.0.0-rc.2", "1.0.0-rc.10", Less),
		("1.0.0-alpha", "1.0.0-1", Greater),
		("1.0.0-canary.1", "1.0.0-canary", Greater),
		("2.0.0+build.5", "2.0.0", Equal),
	] {
		assert_eq!(compare_versions(a, b), order, "{a} vs {b}");
	}
}

#[test]
fn nothing_published_is_a_state_not_a_failure() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	stub.route(&latest_path(), 404, br#"{"error":"no_build"}"#.to_vec());
	assert_eq!(latest(&OMP, &stub.base, service::target(), None), Ok(None));
	check_once(&root, &stub).expect("no build is no failure");
	let state = root.load();
	assert!(state.no_build && state.managed && state.installed.is_none());
	assert!(!root.dir().join("manager.json").exists(), "nothing placed, nothing claimed");
	assert!(!root.current().exists());
	let shown = report(&root, &state, None, None, None);
	assert!(shown.no_build && shown.installed.is_none() && shown.failed.is_none());
	// Another status is a failure.
	stub.route(&latest_path(), 500, Vec::new());
	assert!(check_once(&root, &stub).is_err());
}

#[test]
fn a_check_does_nothing_unless_tern_manages_omp() {
	let stub = Stub::start();
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&OMP, tmp.path().join("omp"), tmp.path());
	stub.publish("18.9.0", &build(1, 100), None);
	check_once(&root, &stub).expect("check");
	assert!(stub.asked.lock().is_empty());
	assert!(!root.dir().exists(), "no folder for a user who never asked");
}

#[test]
fn pruning_keeps_the_newest_the_current_and_the_running() {
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&OMP, tmp.path().join("omp"), tmp.path());
	let versions = root.dir().join("versions");
	fs::create_dir_all(&versions).expect("versions");
	for name in ["17.0.0", "17.5.0", "18.1.0", "18.2.0", "18.10.0", "18.9.0", ".18.11.0.part-1"] {
		fs::write(versions.join(name), name).expect("write");
	}
	let running = versions.join("17.0.0");
	prune(&root, KEEP, Some("17.5.0"), &|path| path == running);
	let mut left: Vec<String> = fs::read_dir(&versions)
		.expect("read")
		.map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
		.collect();
	left.sort();
	assert_eq!(left, ["17.0.0", "17.5.0", "18.10.0", "18.2.0", "18.9.0"]);
	// Stopping keeps only what runs.
	prune(&root, 0, None, &|path| path == running);
	let left: Vec<_> = fs::read_dir(&versions)
		.expect("read")
		.flatten()
		.map(|e| e.path())
		.collect();
	assert_eq!(left, [running]);
}

#[test]
fn stopping_removes_what_tern_made_and_nothing_else() {
	let stub = Stub::start();
	let (tmp, root) = managed();
	stub.publish("18.9.0", &build(1, 1000), None);
	check_once(&root, &stub).expect("install");
	let elsewhere = tmp.path().join("bin/omp");
	fs::create_dir_all(elsewhere.parent().expect("dir")).expect("dir");
	fs::write(&elsewhere, "someone else's omp").expect("other");
	stop(&root, NOWHERE).expect("stop");
	assert!(!root.current().exists() && !root.dir().join("manager.json").exists());
	assert!(!root.dir().join("versions/18.9.0").exists());
	assert_eq!(root.load(), State::default());
	assert_eq!(fs::read_to_string(&elsewhere).expect("other"), "someone else's omp");
	// Stopped: checks ask nothing.
	let asked = stub.asked.lock().len();
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.asked.lock().len(), asked);
}

#[test]
fn a_pane_gets_each_bin_folder_first_on_path_once() {
	let bins = [PathBuf::from("/data/Tern/omp/bin"), PathBuf::from("/data/Tern/ovnfs/bin")];
	let base = vec![
		(String::from("HOME"), String::from("/home/me")),
		(String::from("PATH"), String::from("/usr/bin:/data/Tern/omp/bin:/bin")),
	];
	let mut env = vec![(String::from("TERN_PANE"), String::from("7"))];
	path_first(&mut env, Some(&base), &bins);
	let get = |env: &[(String, String)], key: &str| {
		env.iter()
			.rev()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.clone())
	};
	assert_eq!(
		get(&env, "PATH").as_deref(),
		Some("/data/Tern/omp/bin:/data/Tern/ovnfs/bin:/usr/bin:/bin")
	);
	assert_eq!(
		get(&env, stencil_term::PATH_PREPEND_ENV).as_deref(),
		Some("/data/Tern/omp/bin:/data/Tern/ovnfs/bin")
	);
	assert_eq!(get(&env, "TERN_PANE").as_deref(), Some("7"));
	// A spawn's own PATH (a plugin's filter) is the one kept, with them first.
	let mut env = vec![(String::from("PATH"), String::from("/opt/x/bin"))];
	path_first(&mut env, Some(&base), &bins[..1]);
	assert_eq!(get(&env, "PATH").as_deref(), Some("/data/Tern/omp/bin:/opt/x/bin"));
	assert_eq!(env.iter().filter(|(k, _)| k == "PATH").count(), 1);
	// A folder an earlier call put first (a remote pane's `pbcopy`) stays
	// first after it, for the shell to put back too.
	let mut env = Vec::new();
	path_first(&mut env, Some(&base), &[PathBuf::from("/state/remote-bin")]);
	path_first(&mut env, Some(&base), &bins[..1]);
	assert_eq!(
		get(&env, "PATH").as_deref(),
		Some("/data/Tern/omp/bin:/state/remote-bin:/usr/bin:/bin")
	);
	assert_eq!(
		get(&env, stencil_term::PATH_PREPEND_ENV).as_deref(),
		Some("/data/Tern/omp/bin:/state/remote-bin")
	);
	assert_eq!(
		env.iter()
			.filter(|(k, _)| k == stencil_term::PATH_PREPEND_ENV)
			.count(),
		1
	);
}

#[test]
fn the_link_goes_first_where_it_can_and_never_over_anything_else() {
	let tmp = tempfile::tempdir().expect("tmp");
	let home = tmp.path().join("home");
	let root = Root::at(&OMP, home.join("Library/Application Support/Tern/omp"), &home);
	fs::create_dir_all(root.bin()).expect("bin");
	symlink("../versions/18.9.0", root.current()).expect("bin/omp");
	fs::create_dir_all(root.dir().join("versions")).expect("versions");
	fs::write(root.dir().join("versions/18.9.0"), "omp").expect("omp");
	let (local, user_bin) = (home.join(".local/bin"), home.join("bin"));
	fs::create_dir_all(&local).expect("local");
	fs::create_dir_all(&user_bin).expect("bin");
	// npm's omp is on the PATH after ~/bin but before ~/.local/bin.
	let npm = tmp.path().join("npm/lib/node_modules/omp");
	fs::create_dir_all(&npm).expect("npm");
	fs::write(npm.join("omp"), "npm omp").expect("npm omp");
	let npm_bin = tmp.path().join("npm/bin");
	fs::create_dir_all(&npm_bin).expect("npm bin");
	symlink(npm.join("omp"), npm_bin.join("omp")).expect("npm link");
	let path = format!("{}:{}:{}:/usr/bin", user_bin.display(), npm_bin.display(), local.display());
	let linked = global::link_in(&root, &home, &path, None, &|| None);
	assert_eq!(linked.link, Some(user_bin.join("omp")), "~/bin comes before npm's");
	assert_eq!(fs::read_link(user_bin.join("omp")).expect("link"), root.current());
	assert!(!local.join("omp").exists(), "one link");
	let other = linked.other.expect("npm's omp");
	assert_eq!((other.origin, other.ahead), (Origin::Npm, false));

	// Nothing before the other omp takes it: it goes after, and the other
	// still comes first.
	fs::remove_file(user_bin.join("omp")).expect("rm");
	fs::write(user_bin.join("omp"), "a script of the user's").expect("user omp");
	let linked = global::link_in(&root, &home, &path, None, &|| None);
	assert_eq!(linked.link, Some(local.join("omp")));
	let other = linked.other.expect("the user's omp");
	assert_eq!((other.path, other.ahead), (user_bin.join("omp"), true));
	assert_eq!(
		fs::read_to_string(user_bin.join("omp")).expect("user omp"),
		"a script of the user's",
		"a real file is never replaced"
	);

	// A link Tern didn't make, even a dead one, stays; so does Tern's link
	// already behind the other omp.
	fs::remove_file(local.join("omp")).expect("rm");
	symlink(tmp.path().join("gone/omp"), local.join("omp")).expect("dead");
	let linked = global::link_in(&root, &home, &path, None, &|| None);
	assert_eq!(linked.link, None, "no folder on PATH takes it");
	assert_eq!(fs::read_link(local.join("omp")).expect("dead"), tmp.path().join("gone/omp"));

	// Once the folder before frees up, the link moves there and Tern's
	// earlier one goes.
	fs::remove_file(local.join("omp")).expect("rm");
	symlink(root.current(), local.join("omp")).expect("ours");
	fs::remove_file(user_bin.join("omp")).expect("rm");
	let linked = global::link_in(&root, &home, &path, Some(&local.join("omp")), &|| None);
	assert_eq!(linked.link, Some(user_bin.join("omp")));
	assert!(local.join("omp").symlink_metadata().is_err());
	assert!(!linked.other.expect("npm").ahead);
}

#[test]
fn a_store_install_is_reported_and_left_alone() {
	let tmp = tempfile::tempdir().expect("tmp");
	let home = tmp.path().join("home");
	let root = Root::at(&OMP, home.join("tern/omp"), &home);
	fs::create_dir_all(root.bin()).expect("bin");
	fs::write(root.current(), "omp").expect("omp");
	let profile = home.join(".nix-profile/bin");
	fs::create_dir_all(&profile).expect("profile");
	fs::write(profile.join("omp"), "nix omp").expect("nix omp");
	let local = home.join(".local/bin");
	fs::create_dir_all(&local).expect("local");
	let path = format!("{}:{}", profile.display(), local.display());
	let linked = global::link_in(&root, &home, &path, None, &|| None);
	assert_eq!(linked.link, Some(local.join("omp")));
	let other = linked.other.expect("nix omp");
	assert_eq!((other.origin, other.ahead), (Origin::NixStore, true));
	assert_eq!(fs::read_to_string(profile.join("omp")).expect("nix omp"), "nix omp");
}

#[test]
fn a_source_checkout_is_told_from_installs() {
	let tmp = tempfile::tempdir().expect("tmp");
	let base = fs::canonicalize(tmp.path()).expect("canonical");
	let home = base.join("home");
	fs::create_dir_all(&home).expect("home");
	let file = |path: &Path| {
		fs::create_dir_all(path.parent().expect("dir")).expect("dir");
		fs::write(path, "#!/bin/sh\n").expect("write");
		path.to_path_buf()
	};
	// A checkout (`.git` a folder), run through bun's global bin.
	let repo = base.join("work/pi");
	fs::create_dir_all(repo.join(".git")).expect(".git");
	let script = file(&repo.join("packages/coding-agent/scripts/omp"));
	assert_eq!(global::checkout(&script, &home), Some(repo.clone()));
	// A worktree (`.git` a file).
	let tree = base.join("work/pi-wt");
	file(&tree.join(".git"));
	let worktree = file(&tree.join("dist/omp"));
	assert_eq!(global::checkout(&worktree, &home), Some(tree));
	// Installed under node_modules, even inside a repository.
	let package = file(&repo.join("node_modules/@oh-my-pi/pi-coding-agent/omp"));
	assert_eq!(global::checkout(&package, &home), None);
	// Package stores.
	assert_eq!(global::checkout(Path::new("/nix/store/0abc-omp-18.8.6/bin/omp"), &home), None);
	assert_eq!(global::checkout(Path::new("/opt/homebrew/Cellar/omp/18.8.6/bin/omp"), &home), None);
	// A plain binary, and one under a dotfiles repository in the home folder.
	assert_eq!(global::checkout(&file(&base.join("opt/omp/omp")), &home), None);
	fs::create_dir_all(home.join(".git")).expect("dotfiles");
	assert_eq!(global::checkout(&file(&home.join(".local/bin/omp")), &home), None);

	// What the window sees: bun's link to the checkout's script comes first.
	let root = Root::at(&OMP, home.join("tern/omp"), &home);
	let bun = home.join(".bun/bin");
	fs::create_dir_all(&bun).expect("bun");
	symlink(&script, bun.join("omp")).expect("bun link");
	let other = global::survey_in(&root, &home, &bun.display().to_string()).expect("omp");
	assert_eq!(other.origin, Origin::Checkout);
	assert_eq!(other.dev(), Some(repo.as_path()));
	// A package's omp is no development install.
	symlink(&package, bun.join("omp.pkg")).expect("pkg link");
	fs::rename(bun.join("omp.pkg"), bun.join("omp")).expect("swap");
	let other = global::survey_in(&root, &home, &bun.display().to_string()).expect("omp");
	assert_eq!((other.origin, other.dev()), (Origin::Bun, None));
}

#[test]
fn a_pending_patch_is_waited_for_then_downloaded_alone() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let (old, new) = (build(1, 64 * 1024), build(2, 64 * 1024));
	stub.publish("18.9.0", &old, None);
	check_once(&root, &stub).expect("install");
	// Pending: nothing downloaded, and the next check is due soon though
	// this one just answered.
	stub.publish_pending("18.10.0", &new);
	check_once(&root, &stub).expect("pending");
	assert_eq!((stub.count("/files/omp"), stub.count("/patches/p")), (1, 0));
	assert_eq!(fs::read(root.current()).expect("bin/omp"), old);
	let state = root.load();
	let since = state.waiting.as_ref().expect("waiting").since;
	assert!(state.due(state.checked, true, false), "a pending patch is checked for again");
	assert_eq!(state.retry(account::now()), update::PATCH_RETRY);
	assert_eq!(report(&root, &state, None, None, None).waiting.as_deref(), Some("18.10.0"));
	// Asked again while pending: the wait keeps its start.
	check_once(&root, &stub).expect("pending");
	assert_eq!(root.load().waiting.map(|w| w.since), Some(since));
	assert_eq!(stub.count("/files/omp"), 1);
	// The re-check finds the patch: only it is downloaded.
	let mut patch = Vec::new();
	stencil_hpatch::diff(&old, &new, &mut patch).expect("diff");
	stub.publish("18.10.0", &new, Some((&patch, &sha(&patch), &sha(&old))));
	check_once(&root, &stub).expect("update");
	assert_eq!((stub.count("/files/omp"), stub.count("/patches/p")), (1, 1));
	assert_eq!(fs::read(root.current()).expect("bin/omp"), new);
	let state = root.load();
	assert_eq!(state.waiting, None);
	assert!(!state.due(state.checked, true, false));
	assert_eq!(state.retry(account::now()), RETRY);
}

#[test]
fn a_patch_pending_too_long_gives_way_to_the_whole_file() {
	let stub = Stub::start();
	let (_tmp, root) = managed();
	let (old, new) = (build(1, 4096), build(2, 4096));
	stub.publish("18.9.0", &old, None);
	check_once(&root, &stub).expect("install");
	stub.publish_pending("18.10.0", &new);
	check_once(&root, &stub).expect("pending");
	assert_eq!(stub.count("/files/omp"), 1);
	root
		.update(|state| {
			state.waiting.as_mut().expect("waiting").since =
				account::now() - update::PATCH_WAIT.as_secs() - 1;
		})
		.expect("state");
	check_once(&root, &stub).expect("update");
	assert_eq!(stub.count("/files/omp"), 2);
	assert_eq!(fs::read(root.current()).expect("bin/omp"), new);
	assert_eq!(root.load().waiting, None);
	// A first install has no base to patch: pending changes nothing.
	let (_tmp, fresh) = managed();
	stub.publish_pending("18.10.0", &new);
	check_once(&fresh, &stub).expect("install");
	assert_eq!(fs::read(fresh.current()).expect("bin/omp"), new);
}

#[test]
fn omp_is_offered_once_by_what_the_login_path_runs() {
	let fresh = State::default();
	let found = |origin: Origin| Other {
		path: PathBuf::from("/Users/me/.local/bin/omp"),
		origin,
		ahead: true,
		checkout: None,
	};
	let offer =
		|state: &State, on_path, other: Option<Other>| offer_for(state, on_path, other.as_ref());
	assert_eq!(offer(&fresh, Some(false), None), Some(OfferKind::Install), "no omp anywhere");
	for (origin, source) in [
		(Origin::Homebrew, Source::Homebrew),
		(Origin::Mise, Source::Mise),
		(Origin::Npm, Source::Npm),
		(Origin::Bun, Source::Bun),
		(Origin::Installer, Source::Installer),
		(Origin::Other, Source::Binary(PathBuf::from("/Users/me/.local/bin/omp"))),
	] {
		assert_eq!(
			offer(&fresh, Some(true), Some(found(origin))),
			Some(OfferKind::Takeover(source)),
			"{origin:?}"
		);
	}
	let checkout = Other { checkout: Some(PathBuf::from("/work/pi")), ..found(Origin::Checkout) };
	assert_eq!(offer(&fresh, Some(true), Some(checkout)), None, "a development install");
	assert_eq!(offer(&fresh, Some(true), Some(found(Origin::NixStore))), None, "a store's");
	assert_eq!(offer(&fresh, Some(true), None), None, "only Tern's own on PATH");
	assert_eq!(offer(&fresh, None, None), None, "the login shell hasn't answered");
	let managed = State { managed: true, ..State::default() };
	assert_eq!(offer(&managed, Some(false), None), None);
	assert_eq!(offer(&managed, Some(true), Some(found(Origin::Homebrew))), None);
	let shown = State { offered: true, ..State::default() };
	assert_eq!(offer(&shown, Some(false), None), None);
	assert_eq!(offer(&shown, Some(true), Some(found(Origin::Mise))), None, "one offer per machine");

	// A development checkout, an installed package and a plain binary all
	// count as omp on PATH.
	let tmp = tempfile::tempdir().expect("tmp");
	let base = fs::canonicalize(tmp.path()).expect("canonical");
	let repo = base.join("pi");
	fs::create_dir_all(repo.join(".git")).expect(".git");
	fs::create_dir_all(repo.join("scripts")).expect("scripts");
	fs::write(repo.join("scripts/omp"), "#!/bin/sh\n").expect("script");
	let bun = base.join(".bun/bin");
	fs::create_dir_all(&bun).expect("bun");
	symlink(repo.join("scripts/omp"), bun.join("omp")).expect("link");
	let empty = base.join("empty");
	fs::create_dir_all(&empty).expect("empty");
	let path = |dirs: &[&Path]| {
		std::env::join_paths(dirs)
			.expect("path")
			.into_string()
			.expect("utf-8")
	};
	assert!(!global::any_on(&path(&[&empty]), OMP.exe));
	assert!(global::any_on(&path(&[&empty, &bun]), OMP.exe), "the checkout's omp counts");

	// Claimed: recorded before the window shows it, and never again.
	let root = Root::at(&OMP, base.join("tern/omp"), &base);
	let mise = found(Origin::Mise);
	assert_eq!(claim_offer(&root, Some(true), Some(&mise)), Some(OfferKind::Takeover(Source::Mise)));
	assert!(root.load().offered);
	assert!(
		fs::read_to_string(root.dir().join("state.json"))
			.expect("state")
			.contains("offered")
	);
	assert_eq!(claim_offer(&root, Some(false), None), None, "shown once per machine");
	// Stopping keeps it.
	root.update(|state| state.managed = true).expect("state");
	stop(&root, NOWHERE).expect("stop");
	assert!(root.load().offered && !root.load().managed);
}

#[test]
fn a_window_reports_the_offer_once_when_it_claims_it() {
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&OMP, tmp.path().join("omp"), tmp.path());
	let start = |root: &Root| {
		let (jobs, rx) = flume::unbounded::<Job>();
		let (tx, events) = flume::unbounded();
		let root = root.clone();
		let thread = stencil_thread::Builder::new("tern-omp", stencil_thread::Qos::User)
			.spawn(move || {
				let wake = Wake::Noop;
				run(Some(root), "http://127.0.0.1:9", NOWHERE, true, &rx, &tx, &wake);
			})
			.expect("spawn");
		// The thread reports before it waits for work; no work ends it.
		std::thread::sleep(Duration::from_millis(300));
		drop(jobs);
		thread.join().expect("manager");
		let manager = Manager { jobs: flume::unbounded().0, events, asked: AtomicBool::new(false) };
		manager.poll().expect("report")
	};
	let first = start(&root);
	assert_eq!(first.offer, Some(OfferKind::Install), "{first:?}");
	assert!(!first.managed);
	assert!(root.load().offered);
	let second = start(&root);
	assert_eq!(second.offer, None, "{second:?}");
}

#[test]
fn turning_tool_updates_off_stops_the_scheduled_checks_only() {
	let now = update::CHECK_EVERY.as_secs() * 3;
	let stale = State { managed: true, checked: 0, ..State::default() };
	assert!(stale.due(now, true, false));
	assert!(!stale.due(now, false, false), "off: nothing checks on its own");
	assert!(!stale.due(now, false, true), "a past Check for updates left nothing waiting");
	let waiting = State {
		waiting: Some(update::PatchWait { build: String::from("19.5.0"), since: now }),
		..stale.clone()
	};
	assert!(waiting.due(now, false, true), "the update a Check for updates found goes on");
	assert!(!waiting.due(now, false, false), "one left by an earlier scheduled check doesn't");
	let unmanaged = State { managed: false, ..stale };
	assert!(!unmanaged.due(now, true, true));
}

/// What a native executable starts with here ([`native`]).
const MAGIC: [u8; 4] = if cfg!(target_vendor = "apple") {
	[0xcf, 0xfa, 0xed, 0xfe]
} else {
	*b"\x7fELF"
};

/// A release build's bytes: [`build`]'s after this platform's magic.
fn release(seed: u8, size: usize) -> Vec<u8> {
	let mut bytes = MAGIC.to_vec();
	bytes.extend(build(seed, size));
	bytes
}

/// `path` with `.ext` added: `omp.version`.
fn beside(path: &Path, ext: &str) -> PathBuf {
	path.with_added_extension(ext)
}

/// As [`NOWHERE`], but another omp's `--version` prints what
/// `<file>.version` holds, and leaves `<file>.asked` to show it ran.
const TAKEOVER: Outside = Outside {
	version: |tool, file| {
		fs::write(beside(file, "asked"), "").ok()?;
		(tool.command()?.version_in)(&fs::read(beside(file, "version")).ok()?)
	},
	..NOWHERE
};

/// Homebrew's omp `version` (`bytes`) under `prefix`: the file in its
/// `Cellar`, linked from `bin`; that file and the omp the login shell finds.
fn homebrew(prefix: &Path, version: &str, bytes: &[u8]) -> (PathBuf, Other) {
	let cellar = prefix.join(format!("Cellar/omp/{version}/bin"));
	fs::create_dir_all(&cellar).expect("cellar");
	let file = cellar.join("omp");
	fs::write(&file, bytes).expect("omp");
	fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).expect("mode");
	fs::write(beside(&file, "version"), format!("omp/{version}\n")).expect("version");
	fs::create_dir_all(prefix.join("bin")).expect("bin");
	symlink(&file, prefix.join("bin/omp")).expect("link");
	let other = Other {
		path:     prefix.join("bin/omp"),
		origin:   Origin::Homebrew,
		ahead:    true,
		checkout: None,
	};
	(file, other)
}

/// What a file is: its SHA-256, mode and modification time.
fn fingerprint(path: &Path) -> (String, u32, std::time::SystemTime) {
	let meta = fs::metadata(path).expect("meta");
	(sha256_file(path).expect("sha"), meta.permissions().mode(), meta.modified().expect("mtime"))
}

/// One check of `root` against `stub` with `other` first on the login
/// shell's `PATH`.
fn take_once(root: &Root, stub: &Stub, other: &Other) -> Result<(), String> {
	check(root, &stub.base, TAKEOVER, true, &mut |_| {}, &mut Some(other.clone()))
}

/// The `latest` requests `stub` got, with their queries.
fn latest_asked(stub: &Stub) -> Vec<String> {
	let latest = latest_path();
	stub
		.asked
		.lock()
		.iter()
		.filter(|p| p.split('?').next() == Some(latest.as_str()))
		.cloned()
		.collect()
}

#[test]
fn the_other_omps_version_and_kind_are_read() {
	assert_eq!(version_in(b"omp/18.8.5\n").as_deref(), Some("18.8.5"));
	assert_eq!(version_in(b"omp/18.8.6 darwin-arm64 bun-v1.3.0\n").as_deref(), Some("18.8.6"));
	assert_eq!(version_in(b"2025.9.1 macos-arm64 (2025-09-01)\n"), None, "mise's own");
	assert_eq!(version_in(b"omp/../../etc\n"), None);
	let tmp = tempfile::tempdir().expect("tmp");
	let at = |name: &str, bytes: &[u8]| {
		let path = tmp.path().join(name);
		fs::write(&path, bytes).expect("write");
		path
	};
	assert!(native(&at("release", &release(1, 100))));
	assert!(!native(&at("script", b"#!/usr/bin/env bun\nimport './cli.ts'\n")));
	assert!(!native(&at("short", &MAGIC[..2])));
	assert!(!native(&tmp.path().join("gone")));
}

#[test]
fn a_first_install_copies_the_other_omp_when_it_is_the_newest() {
	let stub = Stub::start();
	let (tmp, root) = managed();
	let bytes = release(1, 64 * 1024);
	let (file, other) = homebrew(&tmp.path().join("brew"), "18.9.0", &bytes);
	let before = fingerprint(&file);
	stub.publish_version("18.9.0", &bytes);
	stub.publish("18.9.0", &bytes, None);
	take_once(&root, &stub, &other).expect("install");
	assert_eq!(
		(stub.count("/files/omp"), stub.count("/files/18.9.0")),
		(0, 0),
		"nothing downloaded"
	);
	assert_eq!(stub.count(&version_path("18.9.0")), 1);
	assert_eq!(latest_asked(&stub), [format!(
		"{}?channel=stable&from_version=18.9.0",
		latest_path()
	)]);
	let copy = root.dir().join("versions/18.9.0");
	assert_eq!(fs::read(&copy).expect("copy"), bytes);
	assert_eq!(fs::metadata(&copy).expect("meta").permissions().mode() & 0o777, 0o755);
	assert_eq!(fs::read(root.current()).expect("bin/omp"), bytes);
	let via =
		Some(Via::Copy { from: Theirs { path: other.path.clone(), origin: Origin::Homebrew } });
	assert_eq!(root.load().installed.and_then(|i| i.via), via);
	assert_eq!(report(&root, &root.load(), None, None, None).via, via);
	assert_eq!(fingerprint(&file), before, "Homebrew's omp untouched");
	assert_eq!(fs::read_link(&other.path).expect("brew link"), file);
}

#[test]
fn a_first_install_patches_the_other_omp_when_it_is_older() {
	let stub = Stub::start();
	let (tmp, root) = managed();
	let (old, new) = (release(1, 64 * 1024), release(2, 64 * 1024));
	let (file, other) = homebrew(&tmp.path().join("brew"), "18.9.0", &old);
	let before = fingerprint(&file);
	stub.publish_version("18.9.0", &old);
	let mut patch = Vec::new();
	stencil_hpatch::diff(&old, &new, &mut patch).expect("diff");
	stub.publish("18.10.0", &new, Some((&patch, &sha(&patch), &sha(&old))));
	take_once(&root, &stub, &other).expect("install");
	assert_eq!(
		(stub.count("/patches/p"), stub.count("/files/omp"), stub.count("/files/18.9.0")),
		(1, 0, 0),
		"only the patch downloaded"
	);
	assert_eq!(latest_asked(&stub), [format!(
		"{}?channel=stable&from_version=18.9.0",
		latest_path()
	)]);
	assert_eq!(sha256_file(root.current()).expect("bin/omp"), sha(&new));
	assert!(!root.dir().join("versions/18.9.0").exists(), "theirs isn't copied");
	let installed = root.load().installed.expect("installed");
	assert_eq!(installed.version, "18.10.0");
	assert_eq!(
		installed.via,
		Some(Via::Patch { from: Some(Theirs { path: other.path, origin: Origin::Homebrew }) })
	);
	assert_eq!(fingerprint(&file), before, "Homebrew's omp untouched");
	let left: Vec<String> = fs::read_dir(root.dir().join("versions"))
		.expect("versions")
		.map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
		.filter(|name| name.starts_with('.'))
		.collect();
	assert!(left.is_empty(), "staged files left: {left:?}");
}

#[test]
fn a_takeover_waits_for_a_pending_patch_then_downloads_only_it() {
	let stub = Stub::start();
	let (tmp, root) = managed();
	let (old, new) = (release(1, 64 * 1024), release(2, 64 * 1024));
	let (file, other) = homebrew(&tmp.path().join("brew"), "18.9.0", &old);
	let before = fingerprint(&file);
	stub.publish_version("18.9.0", &old);
	stub.publish_pending("18.10.0", &new);
	take_once(&root, &stub, &other).expect("pending");
	assert_eq!(stub.count("/files/omp"), 0, "the whole file waits");
	let state = root.load();
	assert_eq!(state.installed, None);
	assert!(state.due(state.checked, true, false));
	assert_eq!(state.retry(account::now()), update::PATCH_RETRY);
	let shown = report(&root, &state, None, None, None);
	assert_eq!((shown.installed, shown.waiting.as_deref()), (None, Some("18.10.0")));
	// The re-check finds the patch: only it is downloaded.
	let mut patch = Vec::new();
	stencil_hpatch::diff(&old, &new, &mut patch).expect("diff");
	stub.publish("18.10.0", &new, Some((&patch, &sha(&patch), &sha(&old))));
	take_once(&root, &stub, &other).expect("update");
	assert_eq!((stub.count("/files/omp"), stub.count("/patches/p")), (0, 1));
	assert_eq!(fs::read(root.current()).expect("bin/omp"), new);
	assert_eq!(root.load().waiting, None);
	assert_eq!(fingerprint(&file), before);

	// Pending past the bound: the whole file.
	let (_tmp, late) = managed();
	stub.publish_pending("18.10.0", &new);
	take_once(&late, &stub, &other).expect("pending");
	late
		.update(|state| {
			state.waiting.as_mut().expect("waiting").since =
				account::now() - update::PATCH_WAIT.as_secs() - 1;
		})
		.expect("state");
	take_once(&late, &stub, &other).expect("install");
	assert_eq!(stub.count("/files/omp"), 1);
	assert_eq!(fs::read(late.current()).expect("bin/omp"), new);
	assert_eq!(late.load().installed.and_then(|i| i.via), Some(Via::Download));
	assert_eq!(fingerprint(&file), before);
}

#[test]
fn another_build_of_the_version_is_no_base() {
	let stub = Stub::start();
	let (tmp, root) = managed();
	let (published, theirs) = (release(1, 32 * 1024), release(9, 32 * 1024));
	let (file, other) = homebrew(&tmp.path().join("brew"), "18.9.0", &theirs);
	let before = fingerprint(&file);
	stub.publish_version("18.9.0", &published);
	stub.publish("18.9.0", &published, None);
	take_once(&root, &stub, &other).expect("install");
	assert_eq!(stub.count("/files/omp"), 1);
	assert_eq!(latest_asked(&stub), [format!("{}?channel=stable", latest_path())]);
	assert_eq!(fs::read(root.current()).expect("bin/omp"), published);
	assert_eq!(root.load().installed.and_then(|i| i.via), Some(Via::Download));
	assert_eq!(fingerprint(&file), before);
	// A version the build service doesn't know: the same.
	let (_tmp, fresh) = managed();
	let (_, unknown) = homebrew(&tmp.path().join("brew2"), "0.0.1", &published);
	take_once(&fresh, &stub, &unknown).expect("install");
	assert_eq!(stub.count("/files/omp"), 2);
	assert_eq!(fresh.load().installed.and_then(|i| i.via), Some(Via::Download));
}

#[test]
fn scripts_and_checkouts_are_neither_run_nor_used() {
	let stub = Stub::start();
	let (tmp, root) = managed();
	let bytes = release(1, 4096);
	stub.publish_version("18.9.0", &bytes);
	stub.publish("18.9.0", &bytes, None);
	// npm's omp: a script.
	let script = tmp
		.path()
		.join("npm/lib/node_modules/@oh-my-pi/pi-coding-agent/omp");
	fs::create_dir_all(script.parent().expect("dir")).expect("npm");
	fs::write(&script, "#!/usr/bin/env bun\nimport './src/cli.ts';\n").expect("script");
	fs::write(beside(&script, "version"), "omp/18.9.0\n").expect("version");
	let npm =
		Other { path: script.clone(), origin: Origin::Npm, ahead: true, checkout: None };
	take_once(&root, &stub, &npm).expect("install");
	assert!(!beside(&script, "asked").exists(), "a script isn't run");
	assert_eq!((stub.count("/files/omp"), stub.count(&version_path("18.9.0"))), (1, 0));
	assert_eq!(root.load().installed.and_then(|i| i.via), Some(Via::Download));
	// A source checkout's omp, even the very file published.
	let (_tmp, fresh) = managed();
	let repo = tmp.path().join("pi");
	let (file, other) = homebrew(&repo, "18.9.0", &bytes);
	let checkout = Other { checkout: Some(repo), origin: Origin::Checkout, ..other };
	take_once(&fresh, &stub, &checkout).expect("install");
	assert!(!beside(&file, "asked").exists(), "a checkout isn't run");
	assert_eq!((stub.count("/files/omp"), stub.count(&version_path("18.9.0"))), (2, 0));
	assert_eq!(fresh.load().installed.and_then(|i| i.via), Some(Via::Download));
}

#[test]
fn a_missing_local_bin_is_made_and_linked_once_the_login_path_has_it() {
	use std::cell::Cell;
	let tmp = tempfile::tempdir().expect("tmp");
	let at = |name: &str| {
		let home = tmp.path().join(name);
		let root = Root::at(&OMP, home.join("tern/omp"), &home);
		fs::create_dir_all(root.bin()).expect("bin");
		fs::write(root.current(), "omp").expect("omp");
		(home.join(".local/bin"), home, root)
	};
	let usr = tmp.path().join("usr/bin");
	fs::create_dir_all(&usr).expect("usr");
	// A fresh machine: ~/.profile puts ~/.local/bin on PATH once it exists.
	let (local, home, root) = at("fresh");
	let before = usr.display().to_string();
	let after = format!("{}:{before}", local.display());
	let asked = Cell::new(0);
	let again = || {
		asked.update(|n| n + 1);
		Some(after.clone())
	};
	let linked = global::link_in(&root, &home, &before, None, &again);
	assert_eq!(linked.link, Some(local.join("omp")));
	assert_eq!(fs::read_link(local.join("omp")).expect("link"), root.current());
	assert_eq!(asked.get(), 1);
	// Then: linked, nothing asked.
	let linked = global::link_in(&root, &home, &after, linked.link.as_deref(), &again);
	assert_eq!((linked.link, asked.get()), (Some(local.join("omp")), 1));
	// A window that asked before the folder was made: its link is there.
	let linked = global::link_in(&root, &home, &before, Some(&local.join("omp")), &again);
	assert_eq!((linked.link, asked.get()), (Some(local.join("omp")), 2));

	// The login shell's PATH still lacks it: no link, the folder stays, and
	// it isn't asked again.
	let (local, home, root) = at("plain");
	let same = || {
		asked.update(|n| n + 1);
		Some(before.clone())
	};
	let linked = global::link_in(&root, &home, &before, None, &same);
	assert_eq!((linked.link, asked.get()), (None, 3));
	assert!(local.is_dir() && local.join("omp").symlink_metadata().is_err());
	global::link_in(&root, &home, &before, None, &same);
	assert_eq!(asked.get(), 3);
}

#[test]
fn a_folder_twice_on_path_hides_no_other_omp() {
	let tmp = tempfile::tempdir().expect("tmp");
	let home = fs::canonicalize(tmp.path())
		.expect("canonical")
		.join("home");
	let root = Root::at(&OMP, home.join("tern/omp"), &home);
	fs::create_dir_all(root.bin()).expect("bin");
	fs::write(root.current(), "omp").expect("omp");
	let local = home.join(".local/bin");
	fs::create_dir_all(&local).expect("local");
	symlink(root.current(), local.join("omp")).expect("ours");
	let mise = home.join(".local/share/mise/installs/omp/18.8.5/bin");
	fs::create_dir_all(&mise).expect("mise");
	fs::write(mise.join("omp"), "mise omp").expect("mise omp");
	// mise activate and ~/.profile each put ~/.local/bin on PATH, once by
	// another path to it.
	let alias = home.join("lb");
	symlink(&local, &alias).expect("alias");
	for twice in [&local, &alias] {
		let path = format!("{}:{}:{}", local.display(), twice.display(), mise.display());
		let other = global::survey_in(&root, &home, &path).expect("mise's omp");
		assert_eq!(
			(&other.path, other.origin, other.ahead),
			(&mise.join("omp"), Origin::Mise, false)
		);
		let linked = global::link_in(&root, &home, &path, Some(&local.join("omp")), &|| None);
		assert_eq!(linked.link, Some(local.join("omp")));
		assert_eq!(linked.other.map(|o| o.path), Some(mise.join("omp")));
	}
}

#[test]
fn ovnfs_names_its_version_as_the_build_service_does() {
	assert_eq!(ovnfs_version_in(b"ovnfs v0.2.3 go1.26.3 darwin/arm64\n").as_deref(), Some("0.2.3"));
	assert_eq!(ovnfs_version_in(b"ovnfs (devel) go1.26.3 linux/amd64\n"), None, "a clone's build");
	assert_eq!(ovnfs_version_in(b"omp/18.8.6\n"), None);
	assert_eq!(ovnfs_version_in(b"ovnfs v../../etc go1.26.3\n"), None);
}

/// A root Tern manages ovnfs in, and its `latest` route.
fn managed_ovnfs() -> (tempfile::TempDir, Root, String) {
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&OVNFS, tmp.path().join("ovnfs"), tmp.path());
	root.update(|state| state.managed = true).expect("state");
	(tmp, root, format!("/api/products/ovnfs/latest/{}", service::target()))
}

/// `latest` (ovnfs's) answering `version`, `bytes` at `/files/<version>`.
fn publish_ovnfs(stub: &Stub, latest: &str, version: &str, bytes: &[u8]) {
	let file = format!("/files/{version}");
	stub.route(latest, 200, answer(version, bytes, &format!("{}{file}", stub.base), ""));
	stub.route(&file, 200, bytes.to_vec());
}

#[test]
fn ovnfs_installs_and_updates_from_its_own_product() {
	let stub = Stub::start();
	let (_tmp, root, latest) = managed_ovnfs();
	let first = build(3, 2048);
	publish_ovnfs(&stub, &latest, "0.2.3", &first);
	check_once(&root, &stub).expect("install");
	assert_eq!(
		fs::read_link(root.dir().join("bin/ovnfs")).expect("link"),
		Path::new("../versions/0.2.3/ovnfs")
	);
	// macOS names a process after its executable's real path.
	let real = fs::canonicalize(root.current()).expect("real");
	assert_eq!(real.file_name().expect("name"), "ovnfs");
	assert_eq!(fs::metadata(&real).expect("meta").permissions().mode() & 0o777, 0o755);
	assert_eq!(fs::read(root.current()).expect("bin/ovnfs"), first);
	assert!(!root.dir().join("manager.json").exists(), "ovnfs reads no manager.json");
	assert_eq!(stub.count(&latest_path()), 0, "omp's product is never asked");
	assert_eq!(stub.asked.lock()[0], format!("{latest}?channel=stable"));

	let newer = build(4, 2048);
	publish_ovnfs(&stub, &latest, "0.10.0", &newer);
	check_once(&root, &stub).expect("update");
	assert_eq!(fs::read(root.current()).expect("bin/ovnfs"), newer);
	assert_eq!(root.load().installed.map(|i| i.version).as_deref(), Some("0.10.0"));
	assert!(
		stub
			.asked
			.lock()
			.contains(&format!("{latest}?channel=stable&from_version=0.2.3"))
	);

	stop(&root, NOWHERE).expect("stop");
	assert!(!root.current().exists() && !root.load().managed);
	let left = fs::read_dir(root.dir().join("versions"))
		.expect("versions")
		.count();
	assert_eq!(left, 0, "every version's folder is gone");
}

#[test]
fn an_ovnfs_installed_as_a_bare_file_stays_until_an_update() {
	let stub = Stub::start();
	let (_tmp, root, latest) = managed_ovnfs();
	// What Tern 1.0.7 and older left: the executable named by its version.
	let old = build(3, 2048);
	let flat = root.dir().join("versions/0.2.3");
	fs::create_dir_all(root.dir().join("versions")).expect("versions");
	fs::create_dir_all(root.bin()).expect("bin");
	fs::write(&flat, &old).expect("ovnfs");
	symlink("../versions/0.2.3", root.current()).expect("bin/ovnfs");
	root
		.update(|state| {
			state.installed =
				Some(Installed { version: String::from("0.2.3"), sha256: sha(&old), via: None });
		})
		.expect("state");
	publish_ovnfs(&stub, &latest, "0.2.3", &old);
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/0.2.3"), 0, "that build isn't downloaded again");
	assert_eq!(fs::read(&flat).expect("ovnfs"), old, "a daemon may run it: not moved");
	// Its link gone, it is put back.
	fs::remove_file(root.current()).expect("unlink");
	check_once(&root, &stub).expect("check");
	assert_eq!(fs::read(root.current()).expect("bin/ovnfs"), old);

	let newer = build(4, 2048);
	publish_ovnfs(&stub, &latest, "0.10.0", &newer);
	check_once(&root, &stub).expect("update");
	assert_eq!(
		fs::canonicalize(root.current()).expect("real"),
		fs::canonicalize(root.dir().join("versions/0.10.0/ovnfs")).expect("new")
	);
	assert_eq!(fs::read(root.current()).expect("bin/ovnfs"), newer);
	// Pruned alike, unless something runs from them.
	let ran = root.dir().join("versions/0.10.0");
	prune(&root, 0, None, &|path| path == ran);
	assert!(!flat.exists() && ran.join("ovnfs").is_file());
	prune(&root, 0, None, &|_| false);
	assert!(!ran.exists());
}

#[test]
fn a_first_ovnfs_install_copies_the_users_release_binary() {
	let stub = Stub::start();
	let (tmp, root, latest) = managed_ovnfs();
	let bytes = release(5, 32 * 1024);
	// What ovnfs's installer leaves: the release file in ~/.local/bin.
	let bin = tmp.path().join("home/.local/bin");
	fs::create_dir_all(&bin).expect("bin");
	let file = bin.join("ovnfs");
	fs::write(&file, &bytes).expect("ovnfs");
	fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).expect("mode");
	fs::write(beside(&file, "version"), "ovnfs v0.2.3 go1.26.3 darwin/arm64\n").expect("version");
	let other =
		Other { path: file.clone(), origin: Origin::Other, ahead: true, checkout: None };
	let before = fingerprint(&file);
	stub.route(
		&format!("/api/products/ovnfs/versions/0.2.3/{}", service::target()),
		200,
		answer("0.2.3", &bytes, &format!("{}/files/0.2.3", stub.base), ""),
	);
	publish_ovnfs(&stub, &latest, "0.2.3", &bytes);
	take_once(&root, &stub, &other).expect("install");
	assert_eq!(stub.count("/files/0.2.3"), 0, "nothing downloaded");
	assert_eq!(fs::read(root.current()).expect("bin/ovnfs"), bytes);
	assert_eq!(
		root.load().installed.and_then(|i| i.via),
		Some(Via::Copy { from: Theirs { path: file.clone(), origin: Origin::Other } })
	);
	assert_eq!(fingerprint(&file), before, "the user's ovnfs untouched");
}

#[test]
fn ovnfs_is_never_offered_unasked() {
	let (_tmp, root, _) = managed_ovnfs();
	root.update(|state| state.managed = false).expect("state");
	assert_eq!(claim_offer(&root, Some(false), None), None);
	assert!(!root.load().offered);
}

// ------------------------------------------------------------------ ABKit

/// A `.tar.gz` build of `entries` (name, bytes, mode), each a file unless
/// its name ends in `/`.
fn tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
	let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
	let mut tar = tar::Builder::new(gz);
	for (name, bytes, mode) in entries {
		let mut header = tar::Header::new_gnu();
		header.set_size(bytes.len() as u64);
		header.set_mode(*mode);
		header.set_entry_type(if name.ends_with('/') {
			tar::EntryType::Directory
		} else {
			tar::EntryType::Regular
		});
		tar.append_data(&mut header, name, *bytes).expect("entry");
	}
	tar.into_inner().expect("tar").finish().expect("gzip")
}

/// An engine build of `version`: its host, a library and (`abkit/lib/
/// current.so`) a link to that library.
fn engine_build(version: &str) -> Vec<u8> {
	let host = format!("ABHost {version}");
	let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
	let mut tar = tar::Builder::new(gz);
	for (name, bytes, mode) in [
		("abkit/", &b""[..], 0o755),
		("abkit/ABHost", host.as_bytes(), 0o755),
		("abkit/lib/libWPEWebKit.so", &b"library"[..], 0o644),
	] {
		let mut header = tar::Header::new_gnu();
		header.set_size(bytes.len() as u64);
		header.set_mode(mode);
		header.set_entry_type(if name.ends_with('/') {
			tar::EntryType::Directory
		} else {
			tar::EntryType::Regular
		});
		tar.append_data(&mut header, name, bytes).expect("entry");
	}
	let mut link = tar::Header::new_gnu();
	link.set_entry_type(tar::EntryType::Symlink);
	link.set_size(0);
	link.set_mode(0o777);
	tar.append_link(&mut link, "abkit/lib/current.so", "libWPEWebKit.so")
		.expect("link");
	tar.into_inner().expect("tar").finish().expect("gzip")
}

/// `latest` answering ABKit `version` with `bytes` at `/files/abkit-<version>`.
fn publish_abkit(stub: &Stub, version: &str, bytes: &[u8]) {
	let file = format!("/files/abkit-{version}");
	let latest = format!("/api/products/abkit/latest/{}", service::target());
	stub.route(&latest, 200, answer(version, bytes, &format!("{}{file}", stub.base), ""));
	stub.route(&file, 200, bytes.to_vec());
}

/// A temporary ABKit root Tern manages, its home folder (with `.o2/lib`)
/// beside it.
fn managed_abkit() -> (tempfile::TempDir, Root) {
	let tmp = tempfile::tempdir().expect("tmp");
	let root = Root::at(&ABKIT, tmp.path().join("tern/abkit"), &tmp.path().join("home"));
	root.update(|state| state.managed = true).expect("state");
	(tmp, root)
}

/// An engine folder Tern didn't install at `root`'s link path, its
/// `VERSION` saying `version`.
fn foreign_engine(root: &Root, version: &str) {
	let dir = root.current();
	fs::create_dir_all(dir).expect("engine");
	fs::write(dir.join("ABHost"), "theirs").expect("host");
	fs::write(dir.join("VERSION"), format!("{version}\n")).expect("VERSION");
}

/// omp's engine `version` in `.o2/lib/abkit-versions`, where omp's link
/// points at the one in use.
fn omp_engine(root: &Root, version: &str) -> PathBuf {
	let dir = root
		.current()
		.with_file_name("abkit-versions")
		.join(version);
	fs::create_dir_all(&dir).expect("engine");
	fs::write(dir.join("ABHost"), "omp's").expect("host");
	fs::write(dir.join("VERSION"), format!("{version}\n")).expect("VERSION");
	dir
}

/// What `.o2/lib` holds besides the link: names starting `.abkit-`.
fn beside_link(root: &Root) -> Vec<String> {
	let lib = root.current().parent().expect("lib");
	fs::read_dir(lib).map_or_default(|entries| {
		entries
			.flatten()
			.map(|e| e.file_name().to_string_lossy().into_owned())
			.filter(|name| name.starts_with(".abkit-"))
			.collect()
	})
}

#[test]
fn abkit_installs_a_newer_build_unpacked_and_linked() {
	let stub = Stub::start();
	let (_tmp, root) = managed_abkit();
	publish_abkit(&stub, "0.1.0", &engine_build("0.1.0"));
	check_once(&root, &stub).expect("install");
	let first = root.dir().join("versions/0.1.0");
	assert_eq!(fs::read_to_string(first.join("ABHost")).expect("host"), "ABHost 0.1.0");
	assert_eq!(fs::read_to_string(first.join("VERSION")).expect("VERSION"), "0.1.0\n");
	let mode = fs::metadata(first.join("ABHost"))
		.expect("meta")
		.permissions()
		.mode();
	assert_eq!(mode & 0o777, 0o755);
	let link = fs::read_link(first.join("lib/current.so")).expect("link");
	assert_eq!(link, Path::new("libWPEWebKit.so"));
	assert_eq!(
		fs::read_to_string(root.dir().join("manager.json")).expect("manager.json"),
		r#"{"manager":"tern","name":"Tern"}"#
	);
	assert_eq!(fs::read_link(root.current()).expect("link"), first);

	publish_abkit(&stub, "0.1.1", &engine_build("0.1.1"));
	check_once(&root, &stub).expect("update");
	let second = root.dir().join("versions/0.1.1");
	assert_eq!(fs::read_link(root.current()).expect("link"), second, "absolute, swapped");
	assert!(first.join("ABHost").is_file(), "the version before stays");
	// What omp reads to know Tern manages it: manager.json two folders above
	// the link's real path.
	let real = fs::canonicalize(root.current()).expect("real");
	assert!(
		real
			.parent()
			.and_then(Path::parent)
			.expect("root")
			.join("manager.json")
			.is_file()
	);
	let report = report(&root, &root.load(), None, None, None);
	assert_eq!(report.installed.as_deref(), Some("0.1.1"));
	assert_eq!(report.link.as_deref(), Some(root.current()));
	assert_eq!(report.occupant, None);
	assert!(
		!stub
			.asked
			.lock()
			.iter()
			.any(|asked| asked.contains("from_version")),
		"whole archives: no patch asked for"
	);
	let versions: Vec<String> = fs::read_dir(root.dir().join("versions"))
		.expect("versions")
		.flatten()
		.map(|e| e.file_name().to_string_lossy().into_owned())
		.filter(|name| name.starts_with('.'))
		.collect();
	assert!(versions.is_empty(), "no staged archive or unpacking left: {versions:?}");
}

#[test]
fn abkit_is_never_downgraded() {
	let stub = Stub::start();
	let (_tmp, root) = managed_abkit();
	let installed = engine_build("0.2.0");
	publish_abkit(&stub, "0.2.0", &installed);
	stub.route(
		&format!("/api/products/abkit/versions/0.2.0/{}", service::target()),
		200,
		answer("0.2.0", &installed, &format!("{}/files/abkit-0.2.0", stub.base), ""),
	);
	check_once(&root, &stub).expect("install");
	publish_abkit(&stub, "0.1.9", &engine_build("0.1.9"));
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/abkit-0.1.9"), 0);
	assert!(!root.dir().join("versions/0.1.9").exists());
	assert_eq!(fs::read_link(root.current()).expect("link"), root.dir().join("versions/0.2.0"));
}

#[test]
fn a_bad_abkit_build_is_refused_and_the_link_stays() {
	let stub = Stub::start();
	let (_tmp, root) = managed_abkit();
	publish_abkit(&stub, "0.1.0", &engine_build("0.1.0"));
	check_once(&root, &stub).expect("install");
	let current = root.dir().join("versions/0.1.0");

	// Its SHA-256 isn't what the build service says.
	let latest = format!("/api/products/abkit/latest/{}", service::target());
	let served = engine_build("0.1.1");
	let mut claimed = served.clone();
	claimed[0] ^= 1;
	stub.route(
		&latest,
		200,
		answer("0.1.1", &claimed, &format!("{}/files/abkit-0.1.1", stub.base), ""),
	);
	stub.route("/files/abkit-0.1.1", 200, served);
	check_once(&root, &stub).expect_err("bad checksum");
	assert_eq!(fs::read_link(root.current()).expect("link"), current);
	assert!(!root.dir().join("versions/0.1.1").exists());

	// No host in it.
	publish_abkit(&stub, "0.1.2", &tar_gz(&[("abkit/lib/libWPEWebKit.so", b"library", 0o644)]));
	let error = check_once(&root, &stub).expect_err("no host");
	assert!(error.contains("ABHost"), "{error}");
	assert_eq!(fs::read_link(root.current()).expect("link"), current);
	assert!(!root.dir().join("versions/0.1.2").exists());
	assert_eq!(root.load().installed.map(|i| i.version).as_deref(), Some("0.1.0"));
	let staged: Vec<_> = fs::read_dir(root.dir().join("versions"))
		.expect("versions")
		.flatten()
		.filter(|e| e.file_name().to_string_lossy().starts_with('.'))
		.collect();
	assert!(staged.is_empty(), "nothing staged left");
}

#[test]
fn abkit_takes_over_a_real_folder_once_nothing_runs_from_it() {
	let stub = Stub::start();
	let (_tmp, root) = managed_abkit();
	foreign_engine(&root, "0.1.0");
	publish_abkit(&stub, "0.1.1", &engine_build("0.1.1"));
	// A host runs from it: it stays, and the build waits beside it.
	let busy =
		Outside { running: || Box::new(|path: &Path| path.ends_with(".o2/lib/abkit")), ..NOWHERE };
	check(&root, &stub.base, busy, true, &mut |_| {}, &mut None).expect("in use");
	assert_eq!(fs::read_to_string(root.current().join("ABHost")).expect("theirs"), "theirs");
	assert!(root.dir().join("versions/0.1.1/ABHost").is_file());
	let seen = report(&root, &root.load(), None, None, None);
	assert_eq!(seen.occupant, Some(Occupant::Unmanaged { version: Some(String::from("0.1.0")) }));
	assert_eq!(seen.link, None);

	// Nothing runs from it any more: moved aside, deleted, linked.
	check_once(&root, &stub).expect("takeover");
	assert_eq!(fs::read_link(root.current()).expect("link"), root.dir().join("versions/0.1.1"));
	assert_eq!(beside_link(&root), Vec::<String>::new(), "retired folder deleted");
	assert_eq!(stub.count("/files/abkit-0.1.1"), 1, "downloaded once");
	assert_eq!(report(&root, &root.load(), None, None, None).occupant, None);
}

#[test]
fn abkit_takes_over_omps_link_and_deletes_its_versions_once_idle() {
	let stub = Stub::start();
	let (_tmp, root) = managed_abkit();
	let running = omp_engine(&root, "0.1.0");
	let idle = omp_engine(&root, "0.0.9");
	symlink(&running, root.current()).expect("omp's link");
	publish_abkit(&stub, "0.1.1", &engine_build("0.1.1"));
	// A host runs from the version omp's link points at (omp starts hosts
	// from the link resolved): the link is replaced all the same, that
	// version stays and the idle one goes.
	let busy = Outside {
		running: || Box::new(|path: &Path| path.ends_with("abkit-versions/0.1.0")),
		..NOWHERE
	};
	check(&root, &stub.base, busy, true, &mut |_| {}, &mut None).expect("takeover");
	assert_eq!(fs::read_link(root.current()).expect("link"), root.dir().join("versions/0.1.1"));
	assert_eq!(fs::read_to_string(running.join("ABHost")).expect("running"), "omp's");
	assert!(!idle.exists(), "the version nothing runs from deleted");
	assert_eq!(beside_link(&root), Vec::<String>::new());
	assert_eq!(report(&root, &root.load(), None, None, None).occupant, None);

	// It stopped: deleted, and `abkit-versions` with it.
	check_once(&root, &stub).expect("check");
	assert!(!root.current().with_file_name("abkit-versions").exists());
	assert_eq!(beside_link(&root), Vec::<String>::new());
	assert_eq!(stub.count("/files/abkit-0.1.1"), 1, "downloaded once");
}

#[test]
fn links_but_omps_are_left_alone() {
	let stub = Stub::start();
	let (tmp, root) = managed_abkit();
	publish_abkit(&stub, "0.1.1", &engine_build("0.1.1"));
	// Into an `abkit-versions` that isn't beside the link.
	let elsewhere = tmp.path().join("elsewhere/abkit-versions/0.1.0");
	fs::create_dir_all(&elsewhere).expect("engine");
	fs::write(elsewhere.join("VERSION"), "0.1.0\n").expect("VERSION");
	fs::create_dir_all(root.current().parent().expect("lib")).expect("lib");
	symlink(&elsewhere, root.current()).expect("their link");
	// omp's versions beside it stay while the link isn't Tern's.
	let omps = omp_engine(&root, "0.1.0");
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/abkit-0.1.1"), 0);
	assert_eq!(fs::read_link(root.current()).expect("their link"), elsewhere);
	assert_eq!(
		report(&root, &root.load(), None, None, None).occupant,
		Some(Occupant::Foreign(elsewhere))
	);
	assert!(omps.join("ABHost").is_file());

	// To `abkit-versions` itself, not a version in it.
	let versions = root.current().with_file_name("abkit-versions");
	fs::remove_file(root.current()).expect("unlink");
	symlink(&versions, root.current()).expect("their link");
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/abkit-0.1.1"), 0);
	assert_eq!(
		report(&root, &root.load(), None, None, None).occupant,
		Some(Occupant::Foreign(versions))
	);

	// omp's link to a local build.
	fs::remove_file(root.current()).expect("unlink");
	symlink(omp_engine(&root, "dev"), root.current()).expect("omp's link");
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/abkit-0.1.1"), 0);
	assert_eq!(report(&root, &root.load(), None, None, None).occupant, Some(Occupant::Dev));
	assert!(omps.join("ABHost").is_file());
}

#[test]
fn a_local_abkit_build_is_left_alone_and_nothing_downloaded() {
	let stub = Stub::start();
	let (_tmp, root) = managed_abkit();
	foreign_engine(&root, "dev");
	publish_abkit(&stub, "0.1.1", &engine_build("0.1.1"));
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/abkit-0.1.1"), 0);
	assert!(
		!fs::symlink_metadata(root.current())
			.expect("dev")
			.file_type()
			.is_symlink()
	);
	assert_eq!(fs::read_to_string(root.current().join("VERSION")).expect("VERSION"), "dev\n");
	let seen = report(&root, &root.load(), None, None, None);
	assert_eq!(seen.occupant, Some(Occupant::Dev));
	assert_eq!(seen.installed, None);
}

#[test]
fn stopping_abkit_removes_only_what_tern_made() {
	let stub = Stub::start();
	let (tmp, root) = managed_abkit();
	publish_abkit(&stub, "0.1.0", &engine_build("0.1.0"));
	check_once(&root, &stub).expect("install");
	let lib = root.current().parent().expect("lib").to_path_buf();
	fs::write(lib.join("other"), "theirs").expect("other");
	stop(&root, NOWHERE).expect("stop");
	assert!(fs::symlink_metadata(root.current()).is_err(), "link removed");
	assert!(!root.dir().join("manager.json").exists());
	assert_eq!(
		fs::read_dir(root.dir().join("versions"))
			.expect("versions")
			.count(),
		0
	);
	assert!(lib.join("other").is_file());

	// A link Tern didn't make: no install, and stopping leaves it.
	let elsewhere = tmp.path().join("WebKitBuild/engine");
	fs::create_dir_all(&elsewhere).expect("build");
	symlink(&elsewhere, root.current()).expect("their link");
	root.update(|state| state.managed = true).expect("state");
	check_once(&root, &stub).expect("check");
	assert_eq!(stub.count("/files/abkit-0.1.0"), 1, "nothing downloaded again");
	assert_eq!(
		report(&root, &root.load(), None, None, None).occupant,
		Some(Occupant::Foreign(elsewhere.clone()))
	);
	stop(&root, NOWHERE).expect("stop");
	assert_eq!(fs::read_link(root.current()).expect("their link"), elsewhere);
}

#[test]
fn pruning_abkit_keeps_versions_something_runs_from() {
	let (_tmp, root) = managed_abkit();
	let versions = root.dir().join("versions");
	for version in ["0.1.0", "0.1.1", "0.1.2", "0.1.3", "0.1.4"] {
		fs::create_dir_all(versions.join(version)).expect("version");
		fs::write(versions.join(version).join("ABHost"), version).expect("host");
	}
	fs::create_dir_all(versions.join(".0.1.5.unpack-1/lib")).expect("staged");
	fs::write(versions.join(".0.1.5.part-1"), "archive").expect("staged");
	// A web process of 0.1.0 still runs.
	let process = versions.join("0.1.0/ABWebProcess");
	prune(&root, KEEP, Some("0.1.4"), &|path| process.starts_with(path));
	let mut left: Vec<String> = fs::read_dir(&versions)
		.expect("read")
		.flatten()
		.map(|e| e.file_name().to_string_lossy().into_owned())
		.collect();
	left.sort();
	assert_eq!(left, ["0.1.0", "0.1.2", "0.1.3", "0.1.4"]);
}

#[test]
fn abkit_archives_that_leave_the_engine_are_refused() {
	let tmp = tempfile::tempdir().expect("tmp");
	let unpacks = |name: &str, archive: &[u8]| {
		let file = tmp.path().join(format!("{name}.tar.gz"));
		fs::write(&file, archive).expect("archive");
		unpack::unpack(&file, unpack::Format::TarGz, &tmp.path().join(name), "ABHost")
	};
	let host = ("abkit/ABHost", &b"host"[..], 0o755);
	assert!(unpacks("good", &engine_build("0.1.0")).is_ok());
	assert!(matches!(
		unpacks("outside", &tar_gz(&[host, ("etc/passwd", b"x", 0o644)])),
		Err(unpack::UnpackError::Unsafe(_))
	));
	// Names the tar crate won't write itself: put in the header by hand.
	let raw = |name: &[u8], kind: tar::EntryType, link: Option<&str>| {
		let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
		let mut tar = tar::Builder::new(gz);
		let mut header = tar::Header::new_old();
		header.set_size(4);
		header.set_mode(0o644);
		header.set_entry_type(tar::EntryType::Regular);
		tar.append_data(&mut header, "abkit/ABHost", &b"host"[..])
			.expect("host");
		let mut header = tar::Header::new_old();
		header.as_old_mut().name[..name.len()].copy_from_slice(name);
		header.set_size(0);
		header.set_mode(0o644);
		header.set_entry_type(kind);
		if let Some(link) = link {
			header.set_link_name(link).expect("link name");
		}
		header.set_cksum();
		tar.append(&header, io::empty()).expect("entry");
		tar.into_inner().expect("tar").finish().expect("gzip")
	};
	for (name, archive) in [
		("dotdot", raw(b"abkit/../evil", tar::EntryType::Regular, None)),
		("absolute", raw(b"/tmp/evil", tar::EntryType::Regular, None)),
		("escape", raw(b"abkit/lib/out", tar::EntryType::Symlink, Some("../../../evil"))),
		("rooted", raw(b"abkit/lib/root", tar::EntryType::Symlink, Some("/etc"))),
		("hard", raw(b"abkit/hard", tar::EntryType::Link, Some("abkit/ABHost"))),
		("device", raw(b"abkit/dev", tar::EntryType::Char, None)),
	] {
		assert!(
			matches!(unpacks(name, &archive), Err(unpack::UnpackError::Unsafe(_))),
			"{name} refused"
		);
		assert!(!tmp.path().join("evil").exists(), "{name}: nothing outside");
	}
	assert!(matches!(
		unpacks("hostless", &tar_gz(&[("abkit/lib/x", b"x", 0o644)])),
		Err(unpack::UnpackError::NoHost(_))
	));
}

/// A ZIP archive of `entries` (name, bytes), stored.
fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
	let (mut out, mut central) = (Vec::new(), Vec::new());
	for (name, data) in entries {
		let mut crc = flate2::Crc::new();
		crc.update(data);
		let (crc, size, offset) = (crc.sum(), data.len() as u32, out.len() as u32);
		let name_len = name.len() as u16;
		out.extend(0x0403_4b50u32.to_le_bytes());
		for half in [20u16, 0, 0, 0, 0] {
			out.extend(half.to_le_bytes());
		}
		for word in [crc, size, size] {
			out.extend(word.to_le_bytes());
		}
		out.extend(name_len.to_le_bytes());
		out.extend(0u16.to_le_bytes());
		out.extend(name.as_bytes());
		out.extend(*data);
		central.extend(0x0201_4b50u32.to_le_bytes());
		for half in [20u16, 20, 0, 0, 0, 0] {
			central.extend(half.to_le_bytes());
		}
		for word in [crc, size, size] {
			central.extend(word.to_le_bytes());
		}
		for half in [name_len, 0, 0, 0, 0] {
			central.extend(half.to_le_bytes());
		}
		central.extend(0u32.to_le_bytes());
		central.extend(offset.to_le_bytes());
		central.extend(name.as_bytes());
	}
	let (start, len, count) = (out.len() as u32, central.len() as u32, entries.len() as u16);
	out.extend(central);
	out.extend(0x0605_4b50u32.to_le_bytes());
	for half in [0u16, 0, count, count] {
		out.extend(half.to_le_bytes());
	}
	out.extend(len.to_le_bytes());
	out.extend(start.to_le_bytes());
	out.extend(0u16.to_le_bytes());
	out
}

#[test]
fn a_zip_abkit_build_unpacks_as_on_windows() {
	let tmp = tempfile::tempdir().expect("tmp");
	let unpacks = |name: &str, archive: &[u8]| {
		let file = tmp.path().join(format!("{name}.zip"));
		fs::write(&file, archive).expect("archive");
		let into = tmp.path().join(name);
		unpack::unpack(&file, unpack::Format::Zip, &into, "ABHost").map(|()| into)
	};
	let engine = unpacks("good", &zip(&[("abkit/ABHost", b"host"), ("abkit/lib/x.dll", b"lib")]))
		.expect("unpacked");
	assert_eq!(fs::read(engine.join("lib/x.dll")).expect("lib"), b"lib");
	assert!(matches!(
		unpacks("escape", &zip(&[("abkit/ABHost", b"host"), ("abkit/../../evil", b"x")])),
		Err(unpack::UnpackError::Unsafe(_))
	));
	assert!(!tmp.path().join("evil").exists());
}
