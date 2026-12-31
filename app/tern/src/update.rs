//! Auto update: a packaged Tern keeps itself on the newest build of its
//! target on `build.stencil.so` (or [`service::BUILD_URL_ENV`]), the way VS
//! Code does.
//!
//! A build knows the commit CI built it from (`TERN_BUILD_COMMIT`, baked in
//! by `tools/build/package-tern.sh`); a development build has none and
//! never updates. The [`Updater`] thread asks the build service
//! (`GET /api/products/tern/latest/{target}`) shortly after launch and then
//! every [`CHECK_EVERY`]. The build service answers anyone: no Stencil
//! account is needed, and a signed-out Tern asks without one. Signed in, the
//! window's check carries the account's access token
//! ([`crate::account::Access`]) to attribute it, and a token the worker can't
//! give in time leaves the check unattributed rather than failed; nothing
//! else that asks for builds (a cloud machine's, a remote host's) sends
//! one. The
//! answer isn't trusted with what the build is: the
//! build's signed manifest (`/web/tern/{version}/tern-build-manifest.txt`
//! and its `.sig`, [`crate::signed`]) must verify with Stencil's release key,
//! be Tern's, of the version answered (stable, for the newest build), and
//! list the answer's archive for the target, and its size and SHA-256 are
//! the manifest's ([`Offer::vouch`]); a build without one, or with any of
//! that wrong, is refused and the check fails with the reason. Only an
//! exact version (the one a cloud machine matches, [`matching`]) older than
//! [`crate::signed::TERN_FLOOR`] is taken without one. It downloads a build
//! of another commit into the cache (`<cache>/updates/<id>/`), checks its
//! size and SHA-256, and unpacks it beside the archive with the platform's
//! own tool (`ditto`, `tar`). On macOS a Developer ID–signed Tern takes only
//! a bundle signed by the same team ([`Install::trusts`]). The builds it
//! resolves for other machines (`tern remote`, cloud machines) are checked
//! the same way before they are named to them. It is then
//! [`Status::Ready`]: [`install`]
//! swaps it in with renames on Restart to Update ([`relaunch`] then starts
//! it), or when the window quits with automatic updates on
//! ([`install_on_quit`]; off, it stays ready for Restart to Update).
//! Meanwhile it is [`Status::Downloading`],
//! then [`Status::Preparing`]; the thread does that work in the utility
//! class rather than its background one, which macOS holds back on a busy
//! machine.
//!
//! The check names the commit installed (`from_commit`), and when the build
//! service has a patch from that build ready (format `tree`, [`tree`]) the
//! update downloads only it, on every platform, if the signed manifest
//! vouches for its result: a tree patch rebuilds the package's folder, not
//! the archive, so the manifest lists, for each archive target, the digest
//! of the tree its archive unpacks to (`tree <digest> <target>`), and the
//! patch's entry list must have that digest before anything is rebuilt
//! ([`tree::reconstruct`]). The new package is then rebuilt where the
//! archive would have been unpacked, from the installed files and the
//! patch, each file written checked against its entry's size and SHA-256,
//! so the result is the signed tree; on macOS `codesign` checks it too
//! ([`Install::trusts`]). A manifest without a `tree` line for the target
//! (older builds) gets no patch used or waited for: the whole archive.
//! Anything wrong with the patch downloads the whole archive instead, in
//! the same check. An answer without a patch that says one is being made
//! (`"patch_pending": true`) downloads nothing: the windows ask again every
//! [`PATCH_RETRY`], and download the whole archive only once the patch has
//! been pending for [`PATCH_WAIT`]. Meanwhile the update is
//! [`Status::Waiting`]; a window whose check found the patch pending sees
//! the wait through even with automatic checks off.
//!
//! What is installed where ([`Install`]): on macOS the `.app` bundle the
//! executable runs from; elsewhere the entries of the package's `tern/`
//! folder (the executable, on Windows also `tern.com`, `conpty.dll` and
//! `OpenConsole.exe`) in the executable's folder, and the package's
//! `LICENSE` and `THIRD-PARTY-NOTICES.txt` only where Tern's notices
//! already are ([`Install::keeps_notices`]). A copy in a package manager's
//! own folders (mise's installs, Homebrew's `Cellar`) never updates itself,
//! writable or not: its manager records which version is there
//! ([`Install::locate`]). Each old entry is renamed aside to
//! `.<name>.old-<stamp>` first (running programs, the session daemon and its
//! `OpenConsole.exe`s among them, keep their open files), the new one
//! renamed into place (copied across volumes), and a failure renames
//! everything back. The next updater start deletes what was set aside.
//!
//! On macOS the bundle instead trades places with the staged one in one
//! step ([`trade`]: `renamex_np` with `RENAME_SWAP`, as Sparkle installs),
//! so its path is never empty: a moment without the bundle has
//! `LaunchServices` post the app's bundle id as uninstalled, which empties
//! the executable UUIDs macOS's Local Network privacy keeps for the app, and
//! programs in Tern's panes then can't reach the local network. The old
//! bundle ends up where the staged one was, under the hidden
//! `.<name>.old-<stamp>` (`LaunchServices` registers no app by a hidden name),
//! and stays there while programs run from it. Remote installs keep such
//! staging folders beside the installation for the same sweep as bundles
//! renamed aside across volumes or on a volume without the swap.
//! Each updater start also has this user's remote service (`tern remote
//! serve`), which the system keeps running across updates, start again as
//! the build installed when it runs one an install replaced
//! ([`crate::daemon::remote::pair::restart_replaced_service`]).
//!
//! Every window is a process of its own, so what they share lives in
//! `<cache>/updates/state.json` ([`Shared`]): when the last check was (a
//! window launching within [`CHECK_EVERY`] of another's check asks no
//! one), the build ready to install, and the build installed on disk,
//! with the executable's size and modification time right after, so the
//! windows still running the old build offer to restart
//! ([`Status::Installed`]). `check.lock` lets one window check at a time;
//! `state.lock` guards the state file and installs.
//!
//! Going back ([`go_back`]): before an install swaps a build in, the build
//! on disk is kept in `<cache>/updates/kept/<stamp>/root`, laid out as its
//! package unpacks ([`Install::pack`]: files hard-linked where the volume
//! allows, else copied; a bundle under a hidden name, so `LaunchServices`
//! doesn't list a second Tern), and [`Shared`] names it with the installation
//! it came from ([`Previous`]). While the build that install brought is still
//! on disk ([`way_back`]) the window offers to go back to it: the kept build
//! is swapped in as an update is, the build it replaces is skipped (no check
//! downloads it again; a newer build installs as usual, which ends the skip),
//! a build ready to install is dropped (quitting would install it over the
//! way back) and the window starts the kept build. Only the newest install
//! keeps its predecessor; the next install, or going back, deletes the
//! folder (on macOS not while a process runs from it).
//!
//! `tern remote update` and the system service updating itself over the
//! link install without a window ([`install_newest`]): the same download,
//! checks, unpack and swap, at once, with no sign-in, staged beside the
//! installation rather than in the cache (they run as root: what they stage
//! is made root's alone, whatever owner the archive carries, so the system
//! service's root-only copy stays root-only).
//!
//! The Tern [`relaunch`] starts knows it ([`restarted`]): its user chose to
//! update, so its window replaces a session daemon of an older protocol
//! without asking again (`view::daemon`).
//!
//! A restart opens one window per window that quit, and the Tern it starts
//! is what opens it: the session daemon keeps panes and structure, never
//! windows. A window starts Tern once ([`relaunch`]); should an older build
//! have started it twice, the second to boot finds the first's claim and
//! exits ([`superseded`]). The Tern it starts opens once the one that quit
//! has exited ([`await_predecessor`]), as a launch from the Dock after a
//! quit would, and shows the windows that quit: their keys come along
//! ([`restored_windows`]), and it takes them as they are at the session
//! daemon, whether or not the daemon has seen the old windows leave.

use std::{
	fs::{self, File},
	io::{self, Read as _, Write as _},
	path::{Path, PathBuf},
	process::{Command, Stdio},
	sync::{
		Arc, LazyLock, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use flume::{Receiver, RecvTimeoutError, Sender};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stencil_encoding::hex;
use stencil_os::user::Env;
use stencil_thread::Wake;

use crate::{
	account::{self, Access},
	managed::packager,
	service::{self, build_url, target},
	signed,
};

#[cfg(target_os = "linux")]
mod hyprland;
mod tree;

/// Set on the Tern [`relaunch`] starts, for [`take_restart_marker`].
const RESTARTED_ENV: &str = "TERN_RESTARTED_TO_UPDATE";

/// Set on the Tern [`relaunch`] starts: the process id of the window that
/// quit to start it, for [`superseded`].
const RESTART_FROM_ENV: &str = "TERN_RESTARTED_FROM";

/// Set on the Tern [`relaunch`] starts: the window keys of the windows that
/// quit to start it, the first window's first, comma-separated (keys are
/// numbers, the first window's empty), for [`restored_windows`].
const RESTART_WINDOWS_ENV: &str = "TERN_RESTARTED_WINDOWS";

/// Restart to Update started this process and nothing took that yet
/// ([`restarted`]).
static RESTARTED: AtomicBool = AtomicBool::new(false);

/// The window that restarted into this process: its process id, or none
/// for a Tern an older build started (which names no one).
static RESTARTED_FROM: OnceLock<Option<u32>> = OnceLock::new();

/// The window keys of the windows that restarted into this process
/// ([`RESTART_WINDOWS_ENV`]); unset for a Tern an older build started.
static RESTARTED_WINDOWS: OnceLock<Vec<String>> = OnceLock::new();

/// This process has started Tern again ([`relaunch`]).
static RELAUNCHED: AtomicBool = AtomicBool::new(false);

/// How long a restart's claim holds ([`claim_restart`]): the duplicates a
/// window starts do so within moments of each other.
const CLAIM_FOR: Duration = Duration::from_secs(10);

/// How long a restarted Tern waits for the one that started it to exit
/// ([`await_predecessor`]); that one quits within moments.
const PREDECESSOR_EXIT: Duration = Duration::from_secs(5);

/// How often the windows together ask for a newer build.
pub const CHECK_EVERY: Duration = Duration::from_hours(1);

/// The product Tern's builds are published under.
const PRODUCT: &str = "tern";

/// How long after launch the first check waits (launch has the network
/// and the disk first).
const FIRST_CHECK: Duration = Duration::from_secs(15);

/// How often the updater reads the shared state again (another window
/// checked, downloaded or installed).
const POLL: Duration = Duration::from_secs(10);

/// The least time between two checks of one window (a failed one is not
/// retried sooner).
const RETRY: Duration = Duration::from_mins(10);

/// How long an update check waits for the account worker's access token,
/// which attributes it, before it goes without one.
const TOKEN_WAIT: Duration = Duration::from_secs(15);

/// How soon a check asks again while the build service makes the patch
/// from the build installed to the one it offers (`patch_pending`):
/// patches take a minute or two, so a few re-checks find it stored. For
/// Tern's updates and omp's ([`crate::managed`]).
pub(crate) const PATCH_RETRY: Duration = Duration::from_secs(20);

/// How long an update waits for its pending patch (counted from the first
/// answer that said it was pending, for that offered build) before it
/// downloads the whole file after all: a patch that takes longer is stuck
/// or dropped from the build service's queue.
pub(crate) const PATCH_WAIT: Duration = Duration::from_mins(3);

/// An update waiting for its patch ([`patch_wait`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PatchWait {
	/// The offered build (Tern's build id, omp's version).
	pub(crate) build: String,
	/// Unix seconds of the first answer that said its patch was pending.
	pub(crate) since: u64,
}

/// Whether the update to `build` waits for its patch at `now`, given the
/// wait so far (`waiting`, for whichever build): the wait, or `None` to go
/// ahead. It waits while the answer has no patch but says one is pending
/// (`pending`), for [`PATCH_WAIT`] from the first such answer for `build`;
/// a first answer later than `now` (the clock went back) starts the wait
/// again rather than stretch it by as much.
pub(crate) fn patch_wait(
	waiting: Option<&PatchWait>,
	build: &str,
	pending: bool,
	now: u64,
) -> Option<PatchWait> {
	if !pending {
		return None;
	}
	let since = waiting
		.filter(|wait| wait.build == build && wait.since <= now)
		.map_or(now, |wait| wait.since);
	(now.saturating_sub(since) < PATCH_WAIT.as_secs())
		.then(|| PatchWait { build: build.to_owned(), since })
}

/// The budget of a request to the build service.
const API_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a download reports its progress at most.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// The clock in Unix seconds.
fn now() -> u64 {
	account::now()
}

// ---------------------------------------------------------------- releases

/// A published build: what an update installs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
	/// The build id (`YYYYMMDD-HHMMSS-<sha7>`).
	pub id:         String,
	/// The workspace version it carries.
	pub version:    String,
	/// The commit it was built from.
	pub commit:     String,
	/// When CI made it (RFC 3339).
	pub created_at: String,
}

impl Release {
	/// How to name it: `0.1.0 (abc1234)`.
	pub fn label(&self) -> String {
		format!("{} ({})", self.version, crate::short_commit(&self.commit))
	}
}

/// The build service's answer for a target: the release, its archive and
/// a short-lived link to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
	/// The build.
	pub(crate) release:       Release,
	/// The archive's file name.
	pub(crate) name:          String,
	/// Its size in bytes.
	pub(crate) size:          u64,
	/// Its SHA-256, lowercase hex.
	pub(crate) sha256:        String,
	/// A short-lived link to it on the build service's own host.
	pub(crate) download:      String,
	/// A tree patch from the build installed, when the build service has
	/// one ready.
	pub(crate) patch:         Option<Patch>,
	/// No patch yet, but the build service is making one
	/// (`"patch_pending": true`): the update waits for it ([`patch_wait`]).
	pub(crate) patch_pending: bool,
	/// The tree digest the build's signed manifest lists for the archive's
	/// target ([`tree`]): a patch is used only when it makes this tree.
	pub(crate) tree:          Option<String>,
}

impl Offer {
	/// The bytes an update expects to download: the patch's, else the
	/// archive's.
	pub(crate) fn download_size(&self) -> u64 {
		self.patch.as_ref().map_or(self.size, |p| p.size)
	}

	/// The offer as the build's signed manifest on `base` has it
	/// ([`signed::signed`]): Tern's, of the version answered (and the one
	/// asked for by name, `exact`; else stable), listing the archive answered
	/// (`Tern-<version>-<target>.zip` or `.tar.gz`) for `target`, whose size,
	/// SHA-256 and tree digest it takes. An `exact` version older than
	/// [`signed::TERN_FLOOR`] without a manifest is taken as answered (with
	/// no tree digest: never patched).
	///
	/// # Errors
	/// Why the build isn't installed, to show.
	fn vouch(self, base: &str, target: &str, exact: Option<&str>) -> Result<Self, String> {
		let version = self.release.version.as_str();
		let refuse = |why: &signed::Refusal| {
			tracing::warn!(build = %self.release.id, reason = %why, "update not signed by Stencil");
			stencil_i18n::tr!(
				"core.update.this_build_isn_t_signed_by_stencil_why",
				why = stencil_i18n::Arg::display(why)
			)
		};
		if let Some(asked) = exact.filter(|asked| *asked != version) {
			let found = version.to_owned();
			return Err(refuse(&signed::Refusal::Version { expected: asked.to_owned(), found }));
		}
		let archive =
			[format!("Tern-{version}-{target}.zip"), format!("Tern-{version}-{target}.tar.gz")];
		if !archive.contains(&self.name) {
			let why =
				signed::Refusal::Missing { name: self.name.clone(), target: target.to_owned() };
			return Err(refuse(&why));
		}
		let wanted = signed::Wanted {
			product: PRODUCT,
			version,
			stable: exact.is_none(),
			target,
			name: &self.name,
		};
		let signed = match signed::signed(base, wanted) {
			Ok(signed) => signed,
			Err(signed::Refusal::Absent)
				if exact.is_some() && !signed::required(version, signed::TERN_FLOOR) =>
			{
				tracing::info!(build = %self.release.id, "unsigned build from before the signing floor taken");
				return Ok(Self { tree: None, ..self });
			},
			Err(why) => return Err(refuse(&why)),
		};
		Ok(Self { size: signed.file.size, sha256: signed.file.sha256, tree: signed.tree, ..self })
	}
}

/// A tree patch ([`tree`]) that makes an [`Offer`]'s package from the files
/// of the build installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Patch {
	/// The build id it starts from.
	pub(crate) from:   String,
	/// Its size in bytes.
	pub(crate) size:   u64,
	/// Its SHA-256, lowercase hex.
	pub(crate) sha256: String,
	/// A short-lived link to it on the build service's own host.
	pub(crate) url:    String,
}

/// `GET /api/products/tern/latest/{target}`'s body.
#[derive(Deserialize)]
struct Latest {
	build:         Release,
	file:          LatestFile,
	download:      String,
	/// Read apart ([`LatestPatch`]): a patch Tern can't use is no reason to
	/// refuse the build.
	#[serde(default)]
	patch:         Option<serde_json::Value>,
	/// The patch from the build named as installed is queued or being made.
	#[serde(default)]
	patch_pending: bool,
}

/// The patch in [`Latest`].
#[derive(Deserialize)]
struct LatestPatch {
	format: String,
	from:   String,
	size:   u64,
	sha256: String,
	url:    String,
}

/// Whether `s` is a SHA-256 in lowercase hex.
pub(crate) fn is_sha256(s: &str) -> bool {
	s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The tree patch in `patch`, when it is one Tern can use.
fn parse_patch(patch: serde_json::Value) -> Option<Patch> {
	let patch: LatestPatch = serde_json::from_value(patch)
		.inspect_err(|error| tracing::warn!(error = %error, "ignoring the update's patch"))
		.ok()?;
	let sha256 = patch.sha256.to_ascii_lowercase();
	(patch.format == "tree" && is_sha256(&sha256)).then_some(Patch {
		from: patch.from,
		size: patch.size,
		sha256,
		url: patch.url,
	})
}

/// The file in [`Latest`].
#[derive(Deserialize)]
struct LatestFile {
	name:   String,
	size:   u64,
	sha256: String,
}

/// Reads the build service's answer, refusing names that could leave the
/// updates folder.
fn parse_offer(body: &[u8]) -> Result<Offer, String> {
	let latest: Latest = serde_json::from_slice(body).map_err(|e| {
		stencil_i18n::tr!(
			"core.update.the_build_service_s_answer_is_not_a_build",
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	let plain = |s: &str| {
		!s.is_empty()
			&& !s.starts_with('.')
			&& s
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
	};
	if !plain(&latest.build.id) || !plain(&latest.file.name) {
		return Err(
			stencil_i18n::tr!("core.update.the_build_service_named_a_build_or_file_tern").into_owned(),
		);
	}
	let sha256 = latest.file.sha256.to_ascii_lowercase();
	if !is_sha256(&sha256) {
		return Err(
			stencil_i18n::tr!("core.update.the_build_service_sent_no_sha_256_for_the").into_owned(),
		);
	}
	Ok(Offer {
		release: latest.build,
		name: latest.file.name,
		size: latest.file.size,
		sha256,
		download: latest.download,
		patch_pending: latest.patch.is_none() && latest.patch_pending,
		patch: latest.patch.and_then(parse_patch),
		tree: None,
	})
}

/// Asks `base` for the newest build of `target`; `None` when it has none.
/// With `from_commit`, the commit of the build installed, the answer
/// carries a patch from it when the build service has one ready. As its
/// signed manifest has it ([`Offer::vouch`]): a build without one is an
/// error.
pub(crate) fn latest(
	base: &str,
	target: &str,
	from_commit: Option<&str>,
) -> Result<Option<Offer>, String> {
	ask(base, request(&latest_url(base, target, from_commit)))?
		.map(|offer| offer.vouch(base, target, None))
		.transpose()
}

/// Where [`latest`] asks `base` for the newest build of `target`, naming
/// `from_commit` when it is a commit.
fn latest_url(base: &str, target: &str, from_commit: Option<&str>) -> String {
	let mut url = format!("{base}/api/products/{PRODUCT}/latest/{target}");
	if let Some(commit) =
		from_commit.filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric()))
	{
		url.push_str("?from_commit=");
		url.push_str(commit);
	}
	url
}

/// Asks `base` for the newest published build of exactly `version` for
/// `target`; `None` when it has none (or `version` can't name one). As its
/// signed manifest has it ([`Offer::vouch`]).
pub(crate) fn exact(base: &str, target: &str, version: &str) -> Result<Option<Offer>, String> {
	let named = !version.is_empty()
		&& !version.starts_with('.')
		&& version
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'));
	if !named {
		return Ok(None);
	}
	// One path segment: a `+` would read as a space.
	let segment = version.replace('+', "%2B");
	ask(base, request(&format!("{base}/api/products/{PRODUCT}/versions/{segment}/{target}")))?
		.map(|offer| offer.vouch(base, target, Some(version)))
		.transpose()
}

/// A `GET url` of the build service, answered in JSON.
fn request(url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
	service::build_http_agent(url, Some(API_TIMEOUT))
		.get(url)
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON)
}

/// Sends `request` ([`request`]) to the build service at `base`: its
/// build, or `None` for `404`.
fn ask(
	base: &str,
	request: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
) -> Result<Option<Offer>, String> {
	let mut response = request.call().map_err(|e| {
		stencil_i18n::tr!(
			"core.update.could_not_reach_base_e",
			base = base,
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	let status = response.status().as_u16();
	let body = response.body_mut().read_to_vec().map_err(|e| {
		stencil_i18n::tr!(
			"core.update.could_not_read_the_answer_from_base_e",
			base = base,
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	match status {
		200 => parse_offer(&body).map(Some),
		404 => Ok(None),
		_ => Err(stencil_i18n::tr!(
			"core.update.the_build_service_answered_status",
			status = stencil_i18n::Arg::display(&status)
		)),
	}
}

/// The newest build of `target` on the build service ([`build_url`]),
/// asked for without a sign-in: what a kick off installs on a machine, or
/// an update installs on a remote host. As its signed manifest has it
/// ([`Offer::vouch`]): the machine checks what it downloads against that
/// SHA-256.
///
/// # Errors
/// The service unreachable or failing, no build of `target`, or one not
/// signed by Stencil.
pub(crate) fn newest(target: &str) -> Result<Offer, String> {
	latest(&build_url(), target, None)?.ok_or_else(|| {
		stencil_i18n::tr!(
			"core.update.the_build_service_has_no_target_build_of_tern",
			target = stencil_i18n::Arg::display(&target)
		)
	})
}

/// The build of `target` a cloud machine runs beside this window, asked
/// for without a sign-in: this Tern's own version ([`crate::VERSION`]) when
/// the build service ([`build_url`]) has it for `target`, so both read and
/// write the same job formats, else the newest.
///
/// # Errors
/// The service unreachable or failing, or no build of `target`.
pub(crate) fn matching(target: &str) -> Result<Offer, String> {
	matching_at(&build_url(), target, crate::VERSION)
}

/// [`matching`] at `base` for `version`.
fn matching_at(base: &str, target: &str, version: &str) -> Result<Offer, String> {
	if let Some(offer) = exact(base, target, version)? {
		return Ok(offer);
	}
	tracing::info!(version, target, "no build of this version for the machine; using the newest");
	latest(base, target, None)?.ok_or_else(|| {
		stencil_i18n::tr!(
			"core.update.the_build_service_has_no_target_build_of_tern",
			target = stencil_i18n::Arg::display(&target)
		)
	})
}

// ------------------------------------------------------------ installation

/// Where this Tern is installed and what an update replaces there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
	/// The folder holding the replaced entries.
	dir:    PathBuf,
	/// The executable, resolved (the path the installed build takes).
	exe:    PathBuf,
	/// macOS: the bundle's name in `dir` (`tern.app`).
	bundle: Option<String>,
}

/// The executable's name inside a package's `tern/` folder.
const PACKAGED_EXE: &str = if cfg!(windows) { "tern.exe" } else { "tern" };

/// What a Windows package holds beside the executable
/// (`tools/build/package-tern.sh`): the console launcher and the `ConPTY`
/// panes run on (`conpty.dll`, loaded by the session daemon, starts an
/// `OpenConsole.exe` per pane). An install replaces them like the rest.
const SIDECARS: &[&str] = if cfg!(windows) {
	&["tern.com", "conpty.dll", "OpenConsole.exe"]
} else {
	&[]
};

/// Tern's license, in every package's `tern/` folder
/// (`tools/build/package-tern.sh`).
const LICENSE: &str = "LICENSE";

/// Tern's third-party notices, beside [`LICENSE`].
const THIRD_PARTY_NOTICES: &str = "THIRD-PARTY-NOTICES.txt";

/// The license and notices: an update installs them only where Tern's
/// notices already are ([`Install::keeps_notices`]), so an executable copied
/// alone into a shared folder gets none and another program's `LICENSE`
/// there stays.
const NOTICES: [&str; 2] = [LICENSE, THIRD_PARTY_NOTICES];

/// The first line of [`THIRD_PARTY_NOTICES`].
const NOTICES_HEADER: &[u8] = b"TERN THIRD-PARTY NOTICES";

/// Whether `path`, an archive path, is one of the package's [`NOTICES`].
fn is_notice(path: &str) -> bool {
	path
		.strip_prefix("tern/")
		.is_some_and(|name| NOTICES.contains(&name))
}

impl Install {
	/// Where the running executable is installed; the reason when it
	/// doesn't update itself (a package manager installed it, on macOS it is
	/// not in an app bundle, or its folder is read-only).
	///
	/// # Errors
	/// The message to show.
	pub fn locate(exe: &Path) -> Result<Self, String> {
		// Tern's own command line (`~/.local/bin/tern`) and other launchers'
		// links: resolve them so macOS finds the app bundle around the
		// executable, not the folder the link is in.
		let exe = dunce::canonicalize(exe).map_err(|e| {
			stencil_i18n::tr!(
				"core.update.tern_can_t_find_itself_e",
				e = stencil_i18n::Arg::display(&e)
			)
		})?;
		if let Some(manager) = packager(&exe) {
			return Err(stencil_i18n::tr!(
				"core.update.a_package_manager_installed_this_tern",
				manager = stencil_i18n::Arg::display(&manager.label())
			));
		}
		let install = Self::of(&exe)?;
		install.probe()?;
		Ok(install)
	}

	/// The executable, resolved: where the installed build runs from after
	/// an install too.
	pub fn exe(&self) -> &Path {
		&self.exe
	}

	/// [`Install::locate`] without the write probe.
	fn of(exe: &Path) -> Result<Self, String> {
		let exe = exe.to_path_buf();
		if cfg!(target_os = "macos") {
			// …/<name>.app/Contents/MacOS/<exe>
			let bundle = exe
				.parent()
				.filter(|p| p.ends_with("Contents/MacOS"))
				.and_then(Path::parent)
				.and_then(Path::parent)
				.filter(|b| b.extension().is_some_and(|e| e == "app"))
				.ok_or_else(|| {
					stencil_i18n::tr!("core.update.this_tern_isn_t_running_from_an_app_bundle")
						.into_owned()
				})?;
			let name = bundle
				.file_name()
				.and_then(|n| n.to_str())
				.ok_or_else(|| {
					stencil_i18n::tr!("core.update.the_app_bundle_s_name_isn_t_utf_8").into_owned()
				})?
				.to_owned();
			let dir = bundle
				.parent()
				.ok_or_else(|| {
					stencil_i18n::tr!("core.update.the_app_bundle_has_no_folder").into_owned()
				})?
				.to_path_buf();
			return Ok(Self { dir, exe, bundle: Some(name) });
		}
		let dir = exe
			.parent()
			.ok_or_else(|| stencil_i18n::tr!("core.update.the_executable_has_no_folder").into_owned())?
			.to_path_buf();
		Ok(Self { dir, exe, bundle: None })
	}

	/// Checks the folder takes new entries.
	fn probe(&self) -> Result<(), String> {
		let probe = self
			.dir
			.join(format!(".tern-update-probe-{}", std::process::id()));
		File::create(&probe).map_err(|e| unwritable(&self.dir, self.bundle.is_some(), &e))?;
		let _ = fs::remove_file(&probe);
		Ok(())
	}

	/// Whether the installation's folder holds Tern's notices (its
	/// [`THIRD_PARTY_NOTICES`] starts with [`NOTICES_HEADER`]), which updates
	/// then refresh along with [`LICENSE`].
	fn keeps_notices(&self) -> bool {
		let Ok(file) = File::open(self.dir.join(THIRD_PARTY_NOTICES)) else {
			return false;
		};
		let mut head = Vec::with_capacity(NOTICES_HEADER.len() + 2);
		if file
			.take(NOTICES_HEADER.len() as u64 + 2)
			.read_to_end(&mut head)
			.is_err()
		{
			return false;
		}
		head
			.strip_prefix(NOTICES_HEADER)
			.is_some_and(|end| end.starts_with(b"\n") || end.starts_with(b"\r\n"))
	}

	/// The archive paths a tree patch for this install builds: all but the
	/// [`NOTICES`] where it doesn't keep them.
	fn patch_keeps(&self) -> impl Fn(&str) -> bool + use<> {
		let notices = self.keeps_notices();
		move |path| notices || !is_notice(path)
	}

	/// What an update unpacked in `root` puts where: (staged, installed)
	/// pairs; [`NOTICES`] only where [`Install::keeps_notices`].
	///
	/// # Errors
	/// The package lacks the bundle or the executable.
	fn entries(&self, root: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
		if let Some(bundle) = &self.bundle {
			return Ok(vec![(staged_bundle(root)?, self.dir.join(bundle))]);
		}
		let folder = root.join("tern");
		if !folder.join(PACKAGED_EXE).is_file() {
			return Err(stencil_i18n::tr!(
				"core.update.the_update_holds_no_tern_packaged_exe",
				PACKAGED_EXE = stencil_i18n::Arg::display(&PACKAGED_EXE)
			));
		}
		let exe_name = self
			.exe
			.file_name()
			.ok_or_else(|| stencil_i18n::tr!("core.update.the_executable_has_no_name").into_owned())?;
		let notices = self.keeps_notices();
		let mut pairs = Vec::new();
		for entry in fs::read_dir(&folder).map_err(|e| e.to_string())? {
			let name = entry.map_err(|e| e.to_string())?.file_name();
			if !notices && NOTICES.iter().any(|n| name == *n) {
				continue;
			}
			let installed = if name == PACKAGED_EXE {
				exe_name.to_owned()
			} else {
				name.clone()
			};
			pairs.push((folder.join(&name), self.dir.join(installed)));
		}
		pairs.sort();
		Ok(pairs)
	}

	/// Where the file at archive path `path` of the installed build's
	/// package is installed, for a tree patch's `from`: on macOS inside the
	/// bundle (the package's `*.app`, whatever the installed one is called),
	/// elsewhere the package's `tern/<name>` entries in the executable's
	/// folder (the executable under its own name). `None` for what the
	/// installation doesn't keep.
	fn source(&self, path: &str) -> Option<PathBuf> {
		let (first, rest) = path.split_once('/')?;
		if let Some(bundle) = &self.bundle {
			return Path::new(first)
				.extension()
				.is_some_and(|e| e == "app")
				.then(|| self.dir.join(bundle).join(rest));
		}
		if first != "tern" {
			return None;
		}
		let (name, inner) = rest
			.split_once('/')
			.map_or((rest, None), |(n, i)| (n, Some(i)));
		let mut installed = if name == PACKAGED_EXE {
			self.dir.join(self.exe.file_name()?)
		} else {
			self.dir.join(name)
		};
		if let Some(inner) = inner {
			installed.push(inner);
		}
		Some(installed)
	}

	/// Checks the update unpacked in `root` is signed as this Tern is. On
	/// macOS a Tern signed with a Developer ID takes only a bundle meeting
	/// its designated requirement (the same identifier and team): the
	/// keychain then keeps trusting it without asking. An ad-hoc signed
	/// Tern (no team) takes any bundle; other platforms check nothing.
	///
	/// # Errors
	/// The update is unsigned or signed by someone else.
	fn trusts(&self, root: &Path) -> Result<(), String> {
		let Some(requirement) = self.requirement()? else {
			return Ok(());
		};
		let verified = Command::new(CODESIGN)
			.args(["--verify", "--strict", "-R"])
			.arg(format!("={requirement}"))
			.arg(staged_bundle(root)?)
			.output()
			.map_err(|e| {
				stencil_i18n::tr!(
					"core.update.couldn_t_check_the_update_s_signature_e",
					e = stencil_i18n::Arg::display(&e)
				)
			})?;
		verified.status.success().ok_or_else(|| {
			stencil_i18n::tr!(
				"core.update.the_update_isn_t_signed_like_this_tern_value1",
				value1 =
					stencil_i18n::Arg::display(&(String::from_utf8_lossy(&verified.stderr).trim()))
			)
		})
	}

	/// The designated requirement of the installed bundle (macOS) when it
	/// names more than the code's hash (an ad-hoc signature's); `None`
	/// elsewhere.
	///
	/// # Errors
	/// `codesign` couldn't run.
	fn requirement(&self) -> Result<Option<String>, String> {
		let Some(bundle) = &self.bundle else {
			return Ok(None);
		};
		// `designated => …` on stdout; an ad-hoc signature's implicit one
		// is a comment (`# designated => cdhash …`).
		let own = Command::new(CODESIGN)
			.args(["-d", "-r-"])
			.arg(self.dir.join(bundle))
			.stderr(Stdio::null())
			.output()
			.map_err(|e| {
				stencil_i18n::tr!(
					"core.update.couldn_t_check_the_update_s_signature_e",
					e = stencil_i18n::Arg::display(&e)
				)
			})?;
		Ok(String::from_utf8_lossy(&own.stdout)
			.lines()
			.find_map(|l| l.strip_prefix("designated => ").map(str::to_owned))
			.filter(|r| !r.starts_with("cdhash")))
	}

	/// The names of the entries an update replaces (their set-aside copies
	/// are `.<name>.old-*`).
	fn names(&self) -> Vec<String> {
		if let Some(bundle) = &self.bundle {
			return vec![bundle.clone()];
		}
		let exe = self
			.exe
			.file_name()
			.map_or_default(|n| n.to_string_lossy().into_owned());
		std::iter::once(exe)
			.chain(SIDECARS.iter().chain(&NOTICES).map(|&n| n.to_owned()))
			.collect()
	}

	/// Puts what an update replaces at this installation into `root` (which
	/// doesn't exist yet) as its package unpacks: on macOS the bundle, hidden
	/// as `.<name>` (`LaunchServices` would list it as a second Tern),
	/// elsewhere the [`Install::names`] present in a `tern/` folder (the
	/// executable as [`PACKAGED_EXE`]; the [`NOTICES`] only where
	/// [`Install::keeps_notices`]), so [`Install::entries`] swaps them
	/// back in. Files are hard-linked where the volume allows (an install
	/// renames, never writes a file in place), else copied.
	///
	/// # Errors
	/// An entry could be neither linked nor copied.
	fn pack(&self, root: &Path) -> io::Result<()> {
		fs::create_dir_all(root)?;
		if let Some(bundle) = &self.bundle {
			return link_tree(&self.dir.join(bundle), &root.join(format!(".{bundle}")));
		}
		let folder = root.join("tern");
		fs::create_dir(&folder)?;
		let exe = self.exe.file_name().ok_or(io::ErrorKind::InvalidInput)?;
		let notices = self.keeps_notices();
		for name in self.names() {
			let from = self.dir.join(&name);
			if (!notices && NOTICES.contains(&name.as_str())) || from.symlink_metadata().is_err() {
				continue;
			}
			let packaged = if exe == name.as_str() {
				PACKAGED_EXE
			} else {
				name.as_str()
			};
			link_tree(&from, &folder.join(packaged))?;
		}
		Ok(())
	}

	/// Deletes what earlier installs set aside (on Windows an executable
	/// still running stays until a later start).
	fn sweep(&self) {
		let Ok(entries) = fs::read_dir(&self.dir) else {
			return;
		};
		let names = self.names();
		for entry in entries.flatten() {
			let name = entry.file_name().to_string_lossy().into_owned();
			let aside = names.iter().any(|n| {
				name
					.strip_prefix('.')
					.and_then(|r| r.strip_prefix(n.as_str()))
					.is_some_and(|r| r.starts_with(".old-") || r.starts_with(".new-"))
			});
			if aside && !runs_from(&entry.path()) {
				let _ = remove(&entry.path());
			}
		}
	}
}

/// macOS's code signing tool ([`Install::trusts`]).
const CODESIGN: &str = "/usr/bin/codesign";

/// Why a Tern can't update itself in `dir`, the folder holding its macOS
/// app bundle (`bundle`) or its executable, which refused a new entry with
/// `error`. Only a bundle on a read-only volume under `/Volumes` (a disk
/// image, confirmed by the read-only-filesystem error) or in App
/// Translocation's read-only mirror of a quarantined app is told to move;
/// one in Applications or anywhere else the user put it isn't: the folder is
/// one this account can't change (`/Applications` for a standard user).
fn unwritable(dir: &Path, bundle: bool, error: &io::Error) -> String {
	if bundle && dir.to_string_lossy().contains("/AppTranslocation/") {
		return stencil_i18n::tr!("core.update_recovery.macos_runs_this_tern_from_a_read_only_copy")
			.into_owned();
	}
	if bundle && dir.starts_with("/Volumes") && error.kind() == io::ErrorKind::ReadOnlyFilesystem {
		return stencil_i18n::tr!("core.update.move_tern_to_the_applications_folder_to_keep_it")
			.into_owned();
	}
	let mut message = stencil_i18n::tr!(
		"core.update.tern_can_t_update_itself_in_value1_error",
		value1 = stencil_i18n::Arg::display(&(dir.display())),
		error = stencil_i18n::Arg::display(&error)
	);
	if error.kind() == io::ErrorKind::PermissionDenied {
		message.push_str(&stencil_i18n::tr!(
			"core.update_recovery.your_account_can_t_change_that_folder_update_tern"
		));
	}
	message
}

/// The app bundle a macOS update unpacked in `root` (`Tern.app`; builds
/// before the display name was set called it `tern.app`), whatever it is
/// named: the installed bundle keeps its own name.
///
/// # Errors
/// `root` holds no bundle with an executable.
fn staged_bundle(root: &Path) -> Result<PathBuf, String> {
	fs::read_dir(root)
		.map_err(|e| e.to_string())?
		.flatten()
		.map(|e| e.path())
		.find(|p| {
			p.extension().is_some_and(|e| e == "app") && p.join("Contents/MacOS/tern").is_file()
		})
		.ok_or_else(|| stencil_i18n::tr!("core.update.the_update_holds_no_app_bundle").into_owned())
}

/// The process's installation, found once (on Linux the executable's path
/// changes once an install renamed it aside: [`locate`] runs at launch).
static INSTALLATION: LazyLock<Result<Install, String>> = LazyLock::new(|| {
	let exe = std::env::current_exe().map_err(|e| {
		stencil_i18n::tr!("core.update.tern_can_t_find_itself_e", e = stencil_i18n::Arg::display(&e))
	})?;
	installation(&exe)
});

/// The installation the executable `exe` runs from, when this build updates
/// itself: a build.stencil.so package in a folder this process may write.
///
/// # Errors
/// The message to show: a development build, not a package, or a
/// read-only folder.
pub fn installation(exe: &Path) -> Result<Install, String> {
	if crate::commit().is_none() {
		return Err(
			stencil_i18n::tr!("core.update.this_is_a_development_build_it_doesn_t_update")
				.into_owned(),
		);
	}
	Install::locate(exe)
}

/// Whether `exe`, a running process's executable, is one an install
/// renamed aside: the process runs a build an update replaced.
///
/// Set-aside entries are `.<name>.old-<stamp>` (on macOS the bundle). On
/// Linux a process's executable path follows the file it started from, so
/// it sees its own.
pub fn replaced(exe: &Path) -> bool {
	exe.components().any(|c| {
		c.as_os_str()
			.to_str()
			.is_some_and(|name| name.starts_with('.') && name.contains(".old-"))
	})
}

/// Whether a running process's executable lies in `path`. On macOS an old
/// daemon left reaping the programs it handed on runs from the bundle an
/// install set aside, and privacy (TCC) holds those programs against it by
/// its executable's path: with the bundle deleted it can't, and they lose
/// iCloud Drive and Tern's other grants. Elsewhere nothing needs the path.
#[cfg(target_os = "macos")]
fn runs_from(path: &Path) -> bool {
	stencil_os::process::executables()
		.iter()
		.any(|exe| exe.starts_with(path))
}

#[cfg(not(target_os = "macos"))]
const fn runs_from(_path: &Path) -> bool {
	false
}

/// Deletes a file, a symlink or a folder with everything in it.
fn remove(path: &Path) -> io::Result<()> {
	if path.symlink_metadata()?.is_dir() {
		fs::remove_dir_all(path)
	} else {
		fs::remove_file(path)
	}
}

/// Copies `from` to `to` (a new path): folders with their contents, symlinks
/// as symlinks, files with their permissions.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
	let meta = from.symlink_metadata()?;
	if meta.is_symlink() {
		return stencil_os::fs::copy_link(from, to);
	}
	if meta.is_dir() {
		fs::create_dir(to)?;
		for entry in fs::read_dir(from)? {
			let entry = entry?;
			copy_tree(&entry.path(), &to.join(entry.file_name()))?;
		}
		return fs::set_permissions(to, meta.permissions());
	}
	fs::copy(from, to).map(drop)
}

/// [`copy_tree`] with each file hard-linked where the volume allows.
fn link_tree(from: &Path, to: &Path) -> io::Result<()> {
	let meta = from.symlink_metadata()?;
	if meta.is_symlink() {
		return stencil_os::fs::copy_link(from, to);
	}
	if meta.is_dir() {
		fs::create_dir(to)?;
		for entry in fs::read_dir(from)? {
			let entry = entry?;
			link_tree(&entry.path(), &to.join(entry.file_name()))?;
		}
		return fs::set_permissions(to, meta.permissions());
	}
	fs::hard_link(from, to).or_else(|_| fs::copy(from, to).map(drop))
}

/// `.<name>.<what>-<stamp>` beside `path`.
fn beside(path: &Path, what: &str, stamp: u64) -> PathBuf {
	let name = path
		.file_name()
		.map_or_default(|n| n.to_string_lossy().into_owned());
	path.with_file_name(format!(".{name}.{what}-{stamp}"))
}

/// Trades the entries at `a` and `b` in one step (`renamex_np` with
/// `RENAME_SWAP`): neither path is ever empty.
///
/// # Errors
/// The rename's: `EXDEV` across volumes, `ENOTSUP` on a volume that can't
/// swap.
#[cfg(target_os = "macos")]
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
	use std::{ffi::CString, os::unix::ffi::OsStrExt as _};
	let c_path = |path: &Path| {
		CString::new(path.as_os_str().as_bytes())
			.map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
	};
	let (a, b) = (c_path(a)?, c_path(b)?);
	// SAFETY: both are NUL-terminated paths that outlive the call.
	if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0 {
		Ok(())
	} else {
		Err(io::Error::last_os_error())
	}
}

/// Has the staged entry and the installed one trade places ([`exchange`]),
/// the staged one first renamed `.<name>.old-<stamp>` in its own folder
/// (`name`: the installed one's): the installed path is never empty, and
/// the old entry ends up at that hidden name beside where the staged one
/// was, out of the installation's folder. Where it ended up; `None`, the
/// staged entry back where it was, where they can't trade: across volumes,
/// or on a volume without the swap.
///
/// # Errors
/// A rename failed (the staged entry is put back when it can be).
#[cfg(target_os = "macos")]
fn trade(staged: &Path, installed: &Path, stamp: u64) -> io::Result<Option<PathBuf>> {
	let name = installed
		.file_name()
		.map_or_default(|n| n.to_string_lossy().into_owned());
	let partner = staged.with_file_name(format!(".{name}.old-{stamp}"));
	fs::rename(staged, &partner)?;
	match exchange(&partner, installed) {
		Ok(()) => Ok(Some(partner)),
		Err(error) => {
			fs::rename(&partner, staged)?;
			if matches!(error.raw_os_error(), Some(libc::EXDEV | libc::ENOTSUP)) {
				Ok(None)
			} else {
				Err(error)
			}
		},
	}
}

/// How [`swap`] put a staged entry in, so a failure can take it out again.
enum Put {
	/// It traded places with the installed entry, which is now at `old`
	/// ([`trade`]).
	#[cfg(target_os = "macos")]
	Traded {
		/// Where the staged entry was.
		staged: PathBuf,
		/// Where the installed one went.
		old:    PathBuf,
	},
	/// The installed entry was renamed aside to this path first.
	Aside(PathBuf),
	/// Nothing was installed there.
	New,
}

/// Moves `from` to `to` (which does not exist): a rename, or across
/// volumes a copy beside `to` renamed into place.
fn place(from: &Path, to: &Path, stamp: u64) -> io::Result<()> {
	match fs::rename(from, to) {
		Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
			let tmp = beside(to, "new", stamp);
			let _ = remove(&tmp);
			copy_tree(from, &tmp)
				.and_then(|()| fs::rename(&tmp, to))
				.inspect_err(|_| {
					let _ = remove(&tmp);
				})
		},
		other => other,
	}
}

/// Swaps each staged entry in for the installed one: on macOS the two trade
/// places where they can ([`trade`]), else the installed one is renamed
/// aside first. On a failure every entry swapped so far goes back.
///
/// # Errors
/// The first rename or copy that failed.
fn swap(pairs: &[(PathBuf, PathBuf)], stamp: u64) -> Result<(), String> {
	let mut done: Vec<(&Path, Put)> = Vec::new();
	let undo = |done: &[(&Path, Put)]| {
		for (installed, put) in done.iter().rev() {
			let aside = match put {
				#[cfg(target_os = "macos")]
				Put::Traded { staged, old } => {
					let back = exchange(old, installed).and_then(|()| fs::rename(old, staged));
					if let Err(error) = back {
						tracing::error!(path = %installed.display(), error = %error, "cannot roll back update");
					}
					continue;
				},
				Put::Aside(aside) => Some(aside),
				Put::New => None,
			};
			if let Err(error) = remove(installed) {
				tracing::error!(path = %installed.display(), error = %error, "cannot remove failed update");
			}
			if let Some(aside) = aside
				&& let Err(error) = fs::rename(aside, installed)
			{
				tracing::error!(path = %installed.display(), error = %error, "cannot roll back update");
			}
		}
	};
	for (staged, installed) in pairs {
		let exists = installed.symlink_metadata().is_ok();
		#[cfg(target_os = "macos")]
		if exists {
			match trade(staged, installed, stamp) {
				Ok(Some(old)) => {
					done.push((installed.as_path(), Put::Traded { staged: staged.clone(), old }));
					continue;
				},
				Ok(None) => {},
				Err(e) => {
					undo(&done);
					return Err(stencil_i18n::tr!(
						"core.update.couldn_t_install_value1_e",
						value1 = stencil_i18n::Arg::display(&(installed.display())),
						e = stencil_i18n::Arg::display(&e)
					));
				},
			}
		}
		let aside = exists.then(|| beside(installed, "old", stamp));
		if let Some(aside) = &aside
			&& let Err(e) = fs::rename(installed, aside)
		{
			undo(&done);
			return Err(stencil_i18n::tr!(
				"core.update.couldn_t_move_value1_aside_e",
				value1 = stencil_i18n::Arg::display(&(installed.display())),
				e = stencil_i18n::Arg::display(&e)
			));
		}
		if let Err(e) = place(staged, installed, stamp) {
			if let Some(aside) = &aside
				&& let Err(error) = fs::rename(aside, installed)
			{
				tracing::error!(path = %installed.display(), error = %error, "cannot restore installed entry");
			}
			undo(&done);
			return Err(stencil_i18n::tr!(
				"core.update.couldn_t_install_value1_e",
				value1 = stencil_i18n::Arg::display(&(installed.display())),
				e = stencil_i18n::Arg::display(&e)
			));
		}
		done.push((installed.as_path(), aside.map_or(Put::New, Put::Aside)));
	}
	Ok(())
}

/// Unpacks `archive` into the empty folder `root` with the platform's tool.
fn unpack(archive: &Path, root: &Path) -> Result<(), String> {
	let _span = tracing::debug_span!("update_unpack", path = %archive.display()).entered();
	let mut command = if cfg!(target_os = "macos") {
		// ditto keeps the bundle's symlinks, modes and signature intact.
		let mut c = Command::new("/usr/bin/ditto");
		c.arg("-x").arg("-k").arg(archive).arg(root);
		c
	} else if cfg!(windows) {
		// bsdtar, shipped with Windows 10 and later, reads zips.
		let system =
			std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
		let mut c = Command::new(system.join(r"System32\tar.exe"));
		c.arg("-xf").arg(archive).arg("-C").arg(root);
		c
	} else {
		let mut c = Command::new("tar");
		c.arg("-xzf").arg(archive).arg("-C").arg(root);
		c
	};
	let output = stencil_os::console::windowless(&mut command)
		.stdin(Stdio::null())
		.output()
		.map_err(|e| {
			stencil_i18n::tr!(
				"core.update.couldn_t_unpack_the_update_e",
				e = stencil_i18n::Arg::display(&e)
			)
		})?;
	tracing::debug!(
		program = %command.get_program().display(),
		status = %output.status,
		"update unpacker exited"
	);
	output.status.success().ok_or_else(|| {
		stencil_i18n::tr!(
			"core.update.couldn_t_unpack_the_update_value1",
			value1 = stencil_i18n::Arg::display(&(String::from_utf8_lossy(&output.stderr).trim()))
		)
	})
}

/// The executable's size and modification time: which build is on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
	/// Bytes.
	len:      u64,
	/// Nanoseconds since the Unix epoch.
	modified: u128,
}

impl Stamp {
	/// `path`'s stamp, when it can be read.
	fn of(path: &Path) -> Option<Self> {
		let meta = fs::metadata(path).ok()?;
		let modified = meta
			.modified()
			.ok()?
			.duration_since(UNIX_EPOCH)
			.ok()?
			.as_nanos();
		Some(Self { len: meta.len(), modified })
	}
}

// ------------------------------------------------------------ shared state

/// What every window shares, in `state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Shared {
	/// Unix seconds of the last check that got an answer.
	#[serde(default)]
	checked:   u64,
	/// The build downloaded and unpacked in `<id>/root`, not installed yet.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	ready:     Option<Release>,
	/// The build last installed, and its executable's stamp right after.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	installed: Option<Installed>,
	/// The offered build whose patch the build service is still making: the
	/// windows check again every [`PATCH_RETRY`] instead of downloading it
	/// whole, for up to [`PATCH_WAIT`].
	#[serde(default, skip_serializing_if = "Option::is_none")]
	waiting:   Option<PatchWait>,
	/// The build `installed` replaced, kept to go back to ([`go_back`]).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	previous:  Option<Previous>,
	/// The build the last [`go_back`] left: no check downloads it again, and
	/// the next install (of a newer build) ends the skip.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	skipped:   Option<Release>,
}

impl Shared {
	/// Whether a window checks at `now` (Unix seconds) on its schedule: the
	/// last check is [`CHECK_EVERY`] old, or an update waits for its patch.
	const fn due(&self, now: u64) -> bool {
		self.waiting.is_some() || now.abs_diff(self.checked) >= CHECK_EVERY.as_secs()
	}

	/// How long a window waits at `now` (Unix seconds) after a check before
	/// the next one: a patch's [`PATCH_RETRY`] while one is pending, else
	/// [`RETRY`]. A wait older than [`PATCH_WAIT`] stays saved when the whole
	/// download that ended it failed: that is a failed check like any other.
	fn retry(&self, now: u64) -> Duration {
		if self
			.waiting
			.as_ref()
			.is_some_and(|wait| now.saturating_sub(wait.since) < PATCH_WAIT.as_secs())
		{
			PATCH_RETRY
		} else {
			RETRY
		}
	}
}

/// A build an install replaced, kept in `kept/<folder>/root` ([`keep`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Previous {
	/// The build ([`on_disk`]: the id and creation time are empty for the
	/// build Tern was installed as, which no update named).
	release: Release,
	/// Its folder in `kept/`.
	folder:  String,
	/// The executable of the installation it came from: only that one goes
	/// back to it (two installations share the cache).
	exe:     PathBuf,
}

/// An install [`Shared`] remembers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Installed {
	/// What was installed.
	release: Release,
	/// Its executable's stamp: still on disk while it matches.
	stamp:   Stamp,
}

/// The updates folder and its files.
#[derive(Clone, Debug)]
struct Store {
	/// `<cache>/updates`.
	dir: PathBuf,
}

impl Store {
	/// The platform's cache folder for Tern.
	fn open() -> Result<Self, String> {
		let dir = Env::current()
			.cache_dir("Tern")
			.ok_or_else(|| {
				stencil_i18n::tr!("core.update.tern_has_no_cache_folder_to_download_updates_to")
					.into_owned()
			})?
			.join("updates");
		fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
		Ok(Self { dir })
	}

	/// The shared state; a missing or unreadable file is none.
	fn load(&self) -> Shared {
		fs::read(self.dir.join("state.json"))
			.inspect_err(|error| {
				if error.kind() != io::ErrorKind::NotFound {
					tracing::warn!(error = %error, "cannot read update state");
				}
			})
			.ok()
			.and_then(|b| {
				serde_json::from_slice(&b)
					.inspect_err(|error| {
						tracing::warn!(
							line = error.line(),
							column = error.column(),
							"cannot decode update state"
						);
					})
					.ok()
			})
			.unwrap_or_default()
	}

	/// [`awaits_restart`], as this store's state has it.
	fn awaits_restart(&self, install: &Install, commit: &str) -> bool {
		restart_pending(&self.load(), install).is_some_and(|release| release.commit == commit)
	}

	/// Replaces the shared state (a rename: readers never see half).
	fn save(&self, shared: &Shared) -> io::Result<()> {
		let tmp = self.dir.join(format!("state.json.{}", std::process::id()));
		let json = serde_json::to_vec_pretty(shared).map_err(io::Error::other)?;
		fs::write(&tmp, json)?;
		fs::rename(&tmp, self.dir.join("state.json"))
	}

	/// Opens lock file `name`.
	fn lock_file(&self, name: &str) -> io::Result<File> {
		File::options()
			.create(true)
			.truncate(false)
			.write(true)
			.open(self.dir.join(name))
	}

	/// Holds the state lock until dropped (installs and state changes).
	fn state_lock(&self) -> io::Result<File> {
		let file = self.lock_file("state.lock")?;
		file.lock()?;
		Ok(file)
	}

	/// The check lock when no other window holds it.
	fn try_check_lock(&self) -> Option<File> {
		let file = self.lock_file("check.lock").ok()?;
		file.try_lock().ok()?;
		Some(file)
	}

	/// The check lock, once the window holding it is done.
	fn check_lock(&self) -> Option<File> {
		let file = self.lock_file("check.lock").ok()?;
		file.lock().ok()?;
		Some(file)
	}

	/// Build `id`'s folder.
	fn build_dir(&self, id: &str) -> PathBuf {
		self.dir.join(id)
	}

	/// Build `id`'s unpacked package.
	fn root(&self, id: &str) -> PathBuf {
		self.build_dir(id).join("root")
	}

	/// Deletes every build folder but `keep`'s (the kept builds,
	/// [`Store::kept`], stay).
	fn prune(&self, keep: Option<&str>) {
		let Ok(entries) = fs::read_dir(&self.dir) else {
			return;
		};
		for entry in entries.flatten() {
			let name = entry.file_name();
			if entry.path().is_dir()
				&& keep.is_none_or(|k| name != k)
				&& name != KEPT
				&& !runs_from(&entry.path())
			{
				let _ = fs::remove_dir_all(entry.path());
			}
		}
	}

	/// The folder of the builds installs replaced, to go back to.
	fn kept(&self) -> PathBuf {
		self.dir.join(KEPT)
	}

	/// Kept build `folder`'s package ([`Install::pack`]).
	fn kept_root(&self, folder: &str) -> PathBuf {
		self.kept().join(folder).join("root")
	}

	/// Deletes every kept build but `keep`'s, unless a process runs from
	/// it (on macOS the build going back replaced, traded into its folder).
	fn sweep_kept(&self, keep: Option<&str>) {
		let Ok(entries) = fs::read_dir(self.kept()) else {
			return;
		};
		for entry in entries.flatten() {
			if keep.is_none_or(|k| entry.file_name() != k) && !runs_from(&entry.path()) {
				let _ = remove(&entry.path());
			}
		}
	}

	/// Hides the macOS bundle in kept build `folder` as [`Install::pack`]
	/// does: Tern 1.0.2 and earlier kept it under its visible name. Not while
	/// a process runs from it ([`runs_from`]).
	fn hide_kept(&self, folder: &str) {
		let Ok(bundle) = staged_bundle(&self.kept_root(folder)) else {
			return;
		};
		let Some(name) = bundle.file_name().and_then(|n| n.to_str()) else {
			return;
		};
		if !name.starts_with('.')
			&& !runs_from(&bundle)
			&& let Err(error) = fs::rename(&bundle, bundle.with_file_name(format!(".{name}")))
		{
			tracing::warn!(error = %error, "cannot hide the build kept to go back to");
		}
	}
}

/// The folder of [`Store::kept`] in the updates folder.
const KEPT: &str = "kept";

/// The build on disk at `install`: the one `shared` last installed while its
/// executable is still there, else this process's own (`None` for a
/// development build, which never updates).
fn on_disk(shared: &Shared, install: &Install) -> Option<Release> {
	match &shared.installed {
		Some(installed) if Stamp::of(&install.exe) == Some(installed.stamp) => {
			Some(installed.release.clone())
		},
		_ => crate::commit().map(|commit| Release {
			id:         String::new(),
			version:    crate::VERSION.to_owned(),
			commit:     commit.to_owned(),
			created_at: String::new(),
		}),
	}
}

/// Keeps the build on disk at `install` ([`on_disk`]) in a fresh folder of
/// [`Store::kept`] named for `stamp`, to go back to once an install
/// replaced it. `None` (logged) when there is no telling which build it is,
/// or it can't be kept: the install goes on without a way back.
fn keep(install: &Install, store: &Store, shared: &Shared, stamp: u64) -> Option<Previous> {
	let release = on_disk(shared, install)?;
	let folder = stamp.to_string();
	let dir = store.kept().join(&folder);
	let _ = remove(&dir);
	match install.pack(&dir.join("root")) {
		Ok(()) => Some(Previous { release, folder, exe: install.exe.clone() }),
		Err(error) => {
			tracing::warn!(error = %error, "cannot keep the installed build to go back to");
			let _ = remove(&dir);
			None
		},
	}
}

/// What going back installs ([`go_back`]): the build kept for `install`
/// when the build on disk replaced it, while that one is still on disk (no
/// other install or copy came over it since).
fn way_back<'a>(store: &Store, install: &Install, shared: &'a Shared) -> Option<&'a Previous> {
	let previous = shared.previous.as_ref()?;
	let installed = shared.installed.as_ref()?;
	(previous.exe == install.exe
		&& previous.release.commit != installed.release.commit
		&& Stamp::of(&install.exe) == Some(installed.stamp)
		&& store.kept_root(&previous.folder).is_dir())
	.then_some(previous)
}

/// Whether a check takes `offer`: another commit than this build's, not
/// installed already, not ready already (and still on disk), and not the
/// build going back left ([`Shared::skipped`]).
fn takes(store: &Store, shared: &Shared, offer: &Release) -> bool {
	Some(offer.commit.as_str()) != crate::commit()
		&& shared
			.skipped
			.as_ref()
			.is_none_or(|s| s.commit != offer.commit)
		&& shared
			.installed
			.as_ref()
			.is_none_or(|i| i.release.id != offer.id)
		&& shared
			.ready
			.as_ref()
			.is_none_or(|r| r.id != offer.id || !store.root(&r.id).is_dir())
}

/// The way back from the build on disk, as the window offers it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Back {
	/// The build Go back installs ([`go_back`]).
	pub previous: Option<Release>,
	/// The build the last Go back left: checks pass it over until a newer
	/// one ships.
	pub skipped:  Option<Release>,
}

/// [`Back`] as `shared` has it for `install`.
fn back(store: &Store, install: &Install, shared: &Shared) -> Back {
	Back {
		previous: way_back(store, install, shared).map(|p| p.release.clone()),
		skipped:  shared.skipped.clone(),
	}
}

/// Reads the way back without starting the updater or signing in.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) fn saved_back() -> Back {
	let Ok(install) = INSTALLATION.as_ref() else {
		return Back::default();
	};
	let Ok(store) = Store::open() else {
		return Back::default();
	};
	back(&store, install, &store.load())
}

/// Whether `shared` names an install on disk that this process doesn't run.
fn restart_pending(shared: &Shared, install: &Install) -> Option<Release> {
	let installed = shared.installed.as_ref()?;
	(Some(installed.release.commit.as_str()) != crate::commit()
		&& Stamp::of(&install.exe) == Some(installed.stamp))
	.then(|| installed.release.clone())
}

/// Whether an update already put build `commit` on disk at `install`, while
/// this process still runs the one it replaced: starting again is enough to
/// run it. `false` when nothing recorded which build is there.
pub(crate) fn awaits_restart(install: &Install, commit: &str) -> bool {
	Store::open().is_ok_and(|store| store.awaits_restart(install, commit))
}

/// Go back: installs the build the one on disk replaced ([`way_back`]) and
/// skips the build it replaces ([`Shared::skipped`]), so only a newer one
/// installs again; a build ready to install is dropped. The release
/// installed: the window then starts it ([`relaunch`]).
///
/// # Errors
/// No build kept to go back to, or the swap failed and was rolled back.
pub fn go_back() -> Result<Release, String> {
	let install = INSTALLATION.as_ref().map_err(Clone::clone)?;
	go_back_to(install, &Store::open()?).inspect_err(|error| {
		tracing::error!(error = %error, "cannot go back to the previous build");
	})
}

/// [`go_back`] for `install` from `store`.
fn go_back_to(install: &Install, store: &Store) -> Result<Release, String> {
	let _span = tracing::debug_span!("update_go_back").entered();
	let _lock = store.state_lock().map_err(|e| e.to_string())?;
	let mut shared = store.load();
	let previous = way_back(store, install, &shared).cloned().ok_or_else(|| {
		stencil_i18n::tr!("core.update.tern_keeps_no_earlier_version_to_go_back_to").into_owned()
	})?;
	tracing::info!(release = %previous.release.label(), "going back to the previous build");
	let pairs = install.entries(&store.kept_root(&previous.folder))?;
	swap(&pairs, now())?;
	let stamp = Stamp::of(&install.exe).ok_or_else(|| {
		stencil_i18n::tr!("core.update.the_installed_executable_can_t_be_read").into_owned()
	})?;
	shared.skipped = shared.installed.take().map(|i| i.release);
	shared.installed = Some(Installed { release: previous.release.clone(), stamp });
	shared.previous = None;
	shared.ready = None;
	shared.waiting = None;
	store.prune(None);
	store.sweep_kept(None);
	store.save(&shared).map_err(|e| e.to_string())?;
	tracing::info!("went back to the previous build");
	Ok(previous.release)
}

// ------------------------------------------------------------------ status

/// Where the update stands, as the window shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
	/// This Tern doesn't update itself: why.
	Unsupported(String),
	/// Nothing to install; up to date as of `checked` (Unix seconds; 0:
	/// never asked).
	Idle {
		/// When a check last got an answer.
		checked: u64,
	},
	/// Asking the build service.
	Checking,
	/// Downloading `release`.
	Downloading {
		/// The build.
		release:  Release,
		/// Bytes so far.
		received: u64,
		/// Bytes in all.
		total:    u64,
	},
	/// Downloaded and verified, making `release` ready: rebuilding it from
	/// its patch, or unpacking it, then checking its signature.
	Preparing {
		/// The build.
		release: Release,
		/// Bytes of the package written so far.
		done:    u64,
		/// The package's bytes in all; 0 while it is unpacked, which tells
		/// nothing of its progress.
		total:   u64,
	},
	/// A newer build waits for its patch from the build service: it
	/// downloads within [`PATCH_WAIT`], whole if the patch doesn't come.
	Waiting,
	/// Downloaded and verified: installs on Restart to Update, or when the
	/// window quits with automatic updates on ([`install_on_quit`]).
	Ready(Release),
	/// Installed on disk (by this window or another): restarting runs it.
	Installed(Release),
	/// The last check failed (retried later).
	Failed(String),
}

impl Status {
	/// The build a restart would bring, when there is one.
	pub const fn pending(&self) -> Option<&Release> {
		match self {
			Self::Ready(release) | Self::Installed(release) => Some(release),
			_ => None,
		}
	}
}

/// What the state says when nothing is under way.
fn settled(store: &Store, install: &Install, shared: &Shared) -> Status {
	if let Some(release) = restart_pending(shared, install) {
		return Status::Installed(release);
	}
	match &shared.ready {
		Some(release) if store.root(&release.id).is_dir() => Status::Ready(release.clone()),
		// A wait past its bound is over: the next check downloads the build
		// whole (unless no one checks, automatic checks off).
		_ if shared
			.waiting
			.as_ref()
			.is_some_and(|wait| now().saturating_sub(wait.since) < PATCH_WAIT.as_secs()) =>
		{
			Status::Waiting
		},
		_ => Status::Idle { checked: shared.checked },
	}
}

// ------------------------------------------------------------------ worker

/// Work for the updater.
enum Job {
	/// Check now (Check for Updates…).
	Check,
	/// Automatic checks on or off.
	Auto(bool),
	/// Keep asking for the build whose patch a check found pending
	/// ([`Updater::follow`]).
	Follow,
}

/// The updater: a thread that checks, downloads and unpacks, reporting
/// [`Status`] and [`Back`] changes and waking the window.
#[derive(Debug)]
pub struct Updater {
	/// Work to do.
	jobs:      Sender<Job>,
	/// What it reports.
	events:    Receiver<Status>,
	/// The way back, as it changes.
	backs:     Receiver<Back>,
	/// Its last check found the patch of a newer build pending, so it asks
	/// again on the wait's schedule ([`Updater::following`]).
	following: Arc<AtomicBool>,
}

impl Updater {
	/// Starts the updater: `access` gets the account's token that attributes
	/// a check while signed in, `auto` checks on a schedule (else only on
	/// [`Updater::check`]), `wake` wakes
	/// the window when the status changes.
	///
	/// # Errors
	/// The thread could not start.
	pub fn start(access: Access, auto: bool, wake: Wake) -> io::Result<Self> {
		let (jobs, rx) = flume::unbounded();
		let (tx, events) = flume::unbounded();
		let (back_tx, backs) = flume::unbounded();
		let following = Arc::new(AtomicBool::new(false));
		let follows = following.clone();
		stencil_thread::Builder::new("tern-update", stencil_thread::Qos::Background)
			.spawn(move || run(&access, auto, &rx, &tx, &back_tx, &follows, &wake))?;
		Ok(Self { jobs, events, backs, following })
	}

	/// Checks now, whatever the schedule.
	pub fn check(&self) {
		let _ = self.jobs.send(Job::Check);
	}

	/// Turns automatic checks on or off.
	pub fn set_auto(&self, on: bool) {
		let _ = self.jobs.send(Job::Auto(on));
	}

	/// The latest status reported since the last poll.
	pub fn poll(&self) -> Option<Status> {
		let mut latest = None;
		while let Ok(status) = self.events.try_recv() {
			latest = Some(status);
		}
		latest
	}

	/// The latest way back reported since the last poll.
	pub fn poll_back(&self) -> Option<Back> {
		self.backs.try_iter().last()
	}

	/// Whether it keeps asking for a build whose patch its last check found
	/// pending, automatic checks on or off: what a manual check leaves
	/// under way.
	pub fn following(&self) -> bool {
		self.following.load(Ordering::Relaxed)
	}

	/// Keeps asking for the build whose patch the updater before this one
	/// found pending ([`Updater::following`]), without a check now and
	/// without turning automatic checks on: the window it ran in closed,
	/// and this one took over.
	pub fn follow(&self) {
		let _ = self.jobs.send(Job::Follow);
	}
}

/// The updater thread; ends when the [`Updater`] goes.
fn run(
	access: &Access,
	mut auto: bool,
	jobs: &Receiver<Job>,
	events: &Sender<Status>,
	backs: &Sender<Back>,
	follows: &AtomicBool,
	wake: &Wake,
) {
	let mut last = None;
	let mut emit = |status: Status| {
		if last.as_ref() != Some(&status) {
			last = Some(status.clone());
			if events.send(status).is_ok() {
				wake.wake();
			}
		}
	};
	let (install, store) = match (&*INSTALLATION, Store::open()) {
		(Ok(install), Ok(store)) => (install, store),
		(Err(why), _) => {
			emit(Status::Unsupported(why.clone()));
			return;
		},
		(_, Err(why)) => {
			emit(Status::Unsupported(why));
			return;
		},
	};
	let lock = sweep_idle(install, &store);
	let mut last_back = None;
	let mut offer_back = |shared: &Shared| {
		let way = back(&store, install, shared);
		if last_back.as_ref() != Some(&way) {
			last_back = Some(way.clone());
			if backs.send(way).is_ok() {
				wake.wake();
			}
		}
	};
	if lock.is_ok() {
		let shared = store.load();
		let kept = shared.previous.as_ref().map(|p| p.folder.as_str());
		store.sweep_kept(kept);
		if let Some(folder) = kept {
			store.hide_kept(folder);
		}
		offer_back(&shared);
	}
	drop(lock);
	// The system keeps this user's remote service running across updates:
	// still on the build an install replaced, it would serve phones an older
	// protocol and, on macOS, lack the Local Network approval that follows
	// the build installed.
	crate::daemon::remote::pair::restart_replaced_service();
	let base = build_url();
	let mut next_try = Instant::now() + FIRST_CHECK;
	// This window's last check found the patch of a newer build pending: it
	// asks again on the wait's schedule even with automatic checks off, as
	// it would finish a download it started.
	let mut following = false;
	loop {
		let manual = match jobs.recv_timeout(POLL) {
			Ok(Job::Check) => true,
			Ok(Job::Auto(on)) => {
				auto = on;
				false
			},
			Ok(Job::Follow) => {
				following = true;
				follows.store(true, Ordering::Relaxed);
				false
			},
			Err(RecvTimeoutError::Timeout) => false,
			Err(RecvTimeoutError::Disconnected) => return,
		};
		let shared = store.load();
		if manual || ((auto || following) && shared.due(now()) && Instant::now() >= next_try) {
			let status = check(&base, access, install, &store, &mut emit);
			let shared = store.load();
			next_try = Instant::now() + shared.retry(now());
			following = shared.waiting.is_some();
			follows.store(following, Ordering::Relaxed);
			emit(status);
			offer_back(&shared);
		} else {
			emit(settled(&store, install, &shared));
			offer_back(&shared);
		}
	}
}

/// Deletes what earlier installs set aside in `install`
/// ([`Install::sweep`]) under `store`'s state lock, which it returns: an
/// install under way holds that lock (Restart to Update in a window that
/// closed since, another Tern), and what it set aside is its way back until
/// it is done. Without the lock (the store cannot be written) no install
/// runs either.
fn sweep_idle(install: &Install, store: &Store) -> io::Result<File> {
	let lock = store.state_lock();
	install.sweep();
	lock
}

/// One check at build service `base`: asks for the newest build and
/// downloads and unpacks it when it is another commit's; the status it ends
/// in.
fn check(
	base: &str,
	access: &Access,
	install: &Install,
	store: &Store,
	emit: &mut impl FnMut(Status),
) -> Status {
	let _span = tracing::debug_span!("update_check").entered();
	tracing::info!("update check started");
	emit(Status::Checking);
	let before = store.load().checked;
	// Another window is checking (or a process forked meanwhile holds the
	// lock for a moment): once it lets go, its outcome is this one's, if
	// it had one.
	let _lock = if let Some(lock) = store.try_check_lock() {
		Some(lock)
	} else {
		let lock = store.check_lock();
		let shared = store.load();
		if shared.checked != before {
			return settled(store, install, &shared);
		}
		lock
	};
	match fetch(base, access, install, store, emit) {
		Ok(()) => {
			tracing::info!("update check completed");
			settled(store, install, &store.load())
		},
		Err(why) => {
			let shared = store.load();
			tracing::warn!("update check failed");
			match settled(store, install, &shared) {
				Status::Idle { .. } | Status::Waiting => Status::Failed(why),
				pending => pending,
			}
		},
	}
}

/// [`check`]'s work under the check lock.
fn fetch(
	base: &str,
	access: &Access,
	install: &Install,
	store: &Store,
	emit: &mut impl FnMut(Status),
) -> Result<(), String> {
	// What is on disk: an install not restarted into yet, else this build.
	let on_disk = restart_pending(&store.load(), install).map(|r| r.commit);
	let from = match &on_disk {
		Some(commit) => Some(commit.as_str()),
		None => crate::commit(),
	};
	// Signed in, the account's token attributes this window's check to it
	// (the build service counts checks per account); one the worker can't
	// give within TOKEN_WAIT leaves it unattributed. Nothing else asking
	// for builds sends one.
	let mut asked = request(&latest_url(base, target(), from));
	match access.token(TOKEN_WAIT) {
		Ok(token) => asked = asked.header("Authorization", &format!("Bearer {token}")),
		Err(why) => tracing::debug!(%why, "checking for updates without a sign-in"),
	}
	let offer = ask(base, asked)?
		.map(|offer| offer.vouch(base, target(), None))
		.transpose()?;
	let mut shared = store.load();
	let checked = now();
	let wanted = offer.filter(|o| takes(store, &shared, &o.release));
	// No patch yet but one coming, and one the signed manifest could vouch
	// for: ask again soon rather than download the whole archive, for a
	// while.
	let waiting = wanted.as_ref().and_then(|o| {
		let pending = o.patch_pending && o.tree.is_some();
		patch_wait(shared.waiting.as_ref(), &o.release.id, pending, checked)
	});
	if let Some(wait) = &waiting {
		tracing::info!(build = %wait.build, since = wait.since, "update waits for its patch");
	}
	if let Some(offer) = wanted.filter(|_| waiting.is_none()) {
		// Downloading and making the package is a minute or so of network,
		// disk and CPU work the window shows the progress of. In the
		// background class macOS runs it only when no other work wants a
		// core and throttles its disk: on a busy Mac that is an hour.
		stencil_thread::set(stencil_thread::Qos::Utility);
		let dir = store.build_dir(&offer.release.id);
		let staged = stage(&offer, install, &dir, &mut |step| {
			let release = offer.release.clone();
			emit(match step {
				Step::Download { received, total } => Status::Downloading { release, received, total },
				Step::Prepare { done, total } => Status::Preparing { release, done, total },
			});
		});
		stencil_thread::set(stencil_thread::Qos::Background);
		staged?;
		let _lock = store.state_lock().map_err(|e| e.to_string())?;
		shared = store.load();
		shared.ready = Some(offer.release.clone());
		store.prune(Some(&offer.release.id));
	} else {
		let _lock = store.state_lock().map_err(|e| e.to_string())?;
		shared = store.load();
	}
	shared.waiting = waiting;
	shared.checked = checked;
	store.save(&shared).map_err(|e| e.to_string())
}

/// The tree patch's file in a staging folder.
const PATCH_FILE: &str = "update.treepatch";

/// How far [`stage`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
	/// Downloading: bytes received and expected.
	Download {
		/// Bytes so far.
		received: u64,
		/// Bytes in all.
		total:    u64,
	},
	/// Downloaded and verified, making the package: bytes of it written and
	/// in all (from a tree patch), or `total` 0 while an archive unpacks.
	Prepare {
		/// Bytes written so far.
		done:  u64,
		/// The package's bytes in all.
		total: u64,
	},
}

/// Downloads `offer` (as its signed manifest has it, [`Offer::vouch`]) into
/// `dir` (emptied first), checks it and unpacks it into `dir/root`,
/// reporting each [`Step`]; on a failure `dir` goes. With a tree patch and
/// the signed tree digest of the archive's target, it first tries that
/// ([`stage_patch`]), and on any failure downloads the archive.
fn stage(
	offer: &Offer,
	install: &Install,
	dir: &Path,
	progress: &mut dyn FnMut(Step),
) -> Result<(), String> {
	let _span = tracing::debug_span!("update_stage").entered();
	let _ = fs::remove_dir_all(dir);
	fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
	let root = dir.join("root");
	if let Some((patch, tree)) = offer.patch.as_ref().zip(offer.tree.as_deref()) {
		match stage_patch(patch, tree, install, dir, &root, progress) {
			Ok(()) => {
				tracing::info!(bytes = patch.size, "update staged from a patch and verified");
				return Ok(());
			},
			Err(why) => {
				tracing::warn!(
					error = %why,
					from = %patch.from,
					"cannot update by patch; downloading the whole build"
				);
				let _ = remove(&root);
			},
		}
	}
	let archive = dir.join(&offer.name);
	download(&offer.download, offer.size, &offer.sha256, &archive, &mut |received, total| {
		progress(Step::Download { received, total });
	})?;
	progress(Step::Prepare { done: 0, total: 0 });
	fs::create_dir(&root).map_err(|e| format!("{}: {e}", root.display()))?;
	let unpacked = unpack(&archive, &root)
		.and_then(|()| install.entries(&root).map(drop))
		.and_then(|()| install.trusts(&root));
	let _ = fs::remove_file(&archive);
	match &unpacked {
		Ok(()) => tracing::info!("update staged and verified"),
		Err(why) => {
			let _ = fs::remove_dir_all(dir);
			tracing::warn!(error = %why, "cannot unpack or verify update");
		},
	}
	unpacked
}

/// Downloads `patch` into `dir` and builds the package in `root` (which
/// doesn't exist yet) from it and the files of `install`, once its entries
/// are the signed tree `tree` ([`tree::reconstruct`]), checked as an unpacked
/// archive is, reporting each [`Step`]. The [`NOTICES`] are left out where
/// the install won't take them, so their absence there never fails the
/// patch.
fn stage_patch(
	patch: &Patch,
	tree: &str,
	install: &Install,
	dir: &Path,
	root: &Path,
	progress: &mut dyn FnMut(Step),
) -> Result<(), String> {
	let file = dir.join(PATCH_FILE);
	let downloaded =
		download(&patch.url, patch.size, &patch.sha256, &file, &mut |received, total| {
			progress(Step::Download { received, total });
		});
	let keep = install.patch_keeps();
	let staged = downloaded
		.and_then(|()| fs::create_dir(root).map_err(|e| format!("{}: {e}", root.display())))
		.and_then(|()| {
			let source = |path: &str| install.source(path);
			tree::reconstruct(&file, tree, &source, &keep, root, &mut |done, total| {
				progress(Step::Prepare { done, total });
			})
		})
		.and_then(|()| install.entries(root).map(drop))
		.and_then(|()| install.trusts(root));
	let _ = fs::remove_file(&file);
	staged
}

/// Downloads `url` to `to`, reporting bytes received and `size`, and checks
/// it is `size` bytes with SHA-256 `sha256` (the builds [`crate::managed`]
/// installs too).
pub(crate) fn download(
	url: &str,
	size: u64,
	sha256: &str,
	to: &Path,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<(), String> {
	let _span = tracing::debug_span!("update_download", bytes = size).entered();
	tracing::info!(bytes = size, "update download started");
	let mut response = service::build_http_agent(url, None)
		.get(url)
		.call()
		.map_err(|e| {
			stencil_i18n::tr!(
				"core.update.couldn_t_download_the_update_e",
				e = stencil_i18n::Arg::display(&e)
			)
		})?;
	let status = response.status().as_u16();
	if status != 200 {
		tracing::warn!(status, "update download rejected");
		return Err(stencil_i18n::tr!(
			"core.update.the_update_s_download_answered_status",
			status = stencil_i18n::Arg::display(&status)
		));
	}
	let mut reader = response.body_mut().with_config().limit(size + 1).reader();
	let mut out = File::create(to).map_err(|e| format!("{}: {e}", to.display()))?;
	let mut hasher = Sha256::new();
	let mut buf = vec![0; 256 * 1024];
	let mut received = 0u64;
	let mut reported = Instant::now();
	progress(0, size);
	loop {
		let n = reader.read(&mut buf).map_err(|e| {
			stencil_i18n::tr!(
				"core.update.the_update_s_download_broke_off_e",
				e = stencil_i18n::Arg::display(&e)
			)
		})?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
		out.write_all(&buf[..n])
			.map_err(|e| format!("{}: {e}", to.display()))?;
		received += n as u64;
		if reported.elapsed() >= PROGRESS_EVERY {
			reported = Instant::now();
			progress(received, size);
		}
	}
	out.sync_all()
		.map_err(|e| format!("{}: {e}", to.display()))?;
	progress(received, size);
	if received != size || hex::encode(&hasher.finalize()) != sha256 {
		tracing::warn!(bytes = received, "update checksum verification failed");
		return Err(
			stencil_i18n::tr!("core.update_recovery.the_downloaded_update_doesn_t_match_its_checksum")
				.into_owned(),
		);
	}
	tracing::info!(bytes = received, "update download verified");
	Ok(())
}

// ---------------------------------------------------------------- installs

/// Installs the build that is ready, if any (Restart to Update, or a quit
/// with automatic updates on: [`install_on_quit`]); the release installed.
///
/// # Errors
/// The install failed and was rolled back (the build stays ready).
pub fn install() -> Result<Option<Release>, String> {
	let Ok(install) = &*INSTALLATION else {
		return Ok(None);
	};
	install_ready(install, &Store::open()?).inspect_err(|error| {
		tracing::error!(error = %error, "cannot install update");
	})
}

/// The last window quits: installs the build that is ready when Update
/// automatically (`auto`) is on, as [`install`]; off, it stays ready (no
/// download again) and only Restart to Update installs it.
///
/// # Errors
/// As [`install`].
pub fn install_on_quit(auto: bool) -> Result<Option<Release>, String> {
	let Ok(install) = &*INSTALLATION else {
		return Ok(None);
	};
	install_quitting(install, &Store::open()?, auto).inspect_err(|error| {
		tracing::error!(error = %error, "cannot install update");
	})
}

/// [`install_on_quit`] into `install` from `store`.
fn install_quitting(
	install: &Install,
	store: &Store,
	auto: bool,
) -> Result<Option<Release>, String> {
	if auto {
		return install_ready(install, store);
	}
	if let Some(release) = store.load().ready {
		tracing::info!(
			release = %release.id,
			"automatic updates off: the ready build waits for Restart to Update"
		);
	}
	Ok(None)
}

/// [`install`] into `install` from `store`, keeping the build it replaces to
/// go back to ([`keep`]; the build kept before goes).
fn install_ready(install: &Install, store: &Store) -> Result<Option<Release>, String> {
	let _span = tracing::debug_span!("update_install").entered();
	let _lock = store.state_lock().map_err(|e| e.to_string())?;
	let mut shared = store.load();
	let Some(release) = shared.ready.clone() else {
		return Ok(None);
	};
	tracing::info!("update install started");
	let root = store.root(&release.id);
	let Ok(pairs) = install.entries(&root) else {
		tracing::warn!(path = %root.display(), "staged update is missing or damaged");
		// Gone or damaged: the next check downloads it again.
		shared.ready = None;
		store.save(&shared).map_err(|e| e.to_string())?;
		return Ok(None);
	};
	let at = now();
	// The build on disk, to go back to.
	let kept = keep(install, store, &shared, at);
	if let Err(why) = swap(&pairs, at) {
		if let Some(kept) = &kept {
			let _ = remove(&store.kept().join(&kept.folder));
		}
		return Err(why);
	}
	let stamp = Stamp::of(&install.exe).ok_or_else(|| {
		stencil_i18n::tr!("core.update.the_installed_executable_can_t_be_read").into_owned()
	})?;
	shared.ready = None;
	shared.installed = Some(Installed { release: release.clone(), stamp });
	shared.previous = kept;
	shared.skipped = None;
	store.prune(None);
	store.sweep_kept(shared.previous.as_ref().map(|p| p.folder.as_str()));
	store.save(&shared).map_err(|e| e.to_string())?;
	tracing::info!("update installed");
	Ok(Some(release))
}

/// Installs the newest build of this target on build service `base` over
/// `install` at once, with no window to quit first (`tern remote update`,
/// and the system service updating itself over the link).
///
/// Asked for without a sign-in, downloaded, checked, unpacked and swapped
/// in, staged in a folder beside the installation (on its volume, and
/// nowhere a user owns: it runs as root). `announce` hears the build and
/// the bytes it expects to download (a patch's, when the build service has
/// one from this build) before the download starts, `progress` the bytes
/// received and expected as it goes. `None` when the newest build is this
/// one's commit.
///
/// # Errors
/// The build service failed or has no build for this target,
/// the build isn't signed by Stencil ([`Offer::vouch`]), the download
/// failed its checks, the package isn't signed like this Tern (macOS), or
/// the swap failed and was rolled back.
pub fn install_newest(
	base: &str,
	install: &Install,
	announce: &mut dyn FnMut(&Release, u64),
	progress: &mut dyn FnMut(u64, u64),
) -> Result<Option<Release>, String> {
	let _span = tracing::debug_span!("update_install_newest").entered();
	let offer = latest(base, target(), crate::commit())?.ok_or_else(|| {
		stencil_i18n::tr!(
			"core.update.base_has_no_tern_build_for_value2",
			base = base,
			value2 = stencil_i18n::Arg::display(&(target()))
		)
	})?;
	if Some(offer.release.commit.as_str()) == crate::commit() {
		return Ok(None);
	}
	announce(&offer.release, offer.download_size());
	install_offer(&offer, install, progress)?;
	Ok(Some(offer.release))
}

/// Installs `offer` over `install` at once: downloaded (reporting bytes
/// received and expected), checked, unpacked (or made from its tree patch)
/// and swapped in, staged beside the installation (on its volume).
/// What is left of earlier installs is swept first.
/// The offer is as its signed manifest has it where it was resolved
/// ([`Offer::vouch`]: by [`install_newest`], or by the window that sent it
/// over the link, [`newest`]).
///
/// # Errors
/// The download failed its checks, the package isn't signed like this
/// Tern (macOS), or the swap failed and was rolled back.
pub(crate) fn install_offer(
	offer: &Offer,
	install: &Install,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<(), String> {
	install.sweep();
	let id = format!("{}-{}", now(), std::process::id());
	let dir = install.dir.join(format!(".tern-update-{id}"));
	let mut downloading = |step: Step| {
		if let Step::Download { received, total } = step {
			progress(received, total);
		}
	};
	let installed = stage(offer, install, &dir, &mut downloading)
		.and_then(|()| root_owned_if_root(&dir.join("root")))
		.and_then(|()| install.entries(&dir.join("root")))
		.and_then(|pairs| swap(&pairs, now()));
	// On macOS `trade` left the old bundle inside `dir`. Keep its path
	// resolvable for the daemon reaping the programs it started. Only name
	// the folder for `Install::sweep` once staging is over: a concurrent
	// sweep must never remove an update still being prepared.
	if let Some(bundle) = &install.bundle
		&& runs_from(&dir)
	{
		let aside = install.dir.join(format!(".{bundle}.old-{id}"));
		if let Err(error) = fs::rename(&dir, &aside) {
			tracing::warn!(path = %dir.display(), %error, "leaving a running build in its staging folder");
		}
	} else {
		let _ = fs::remove_dir_all(&dir);
	}
	installed?;
	tracing::info!("update installed");
	Ok(())
}

/// Makes what an install staged in `root` root's alone when this process
/// is root (the system service updating its root-owned copy): archives
/// carry their builder's owner, which `tar` run as root keeps, and a copy
/// another user could change would hand them root.
///
/// # Errors
/// What could not be changed, to show.
#[cfg_attr(
	not(unix),
	expect(
		clippy::missing_const_for_fn,
		clippy::unnecessary_wraps,
		reason = "only Unix changes owners and can fail"
	)
)]
fn root_owned_if_root(root: &Path) -> Result<(), String> {
	#[cfg(unix)]
	if stencil_os::user::is_root() {
		return make_root_only(root).map_err(|e| format!("{}: {e}", root.display()));
	}
	let _ = root;
	Ok(())
}

/// Gives `path` and everything below it (symbolic links not followed) to
/// root, taking group and others' write permission away, so that
/// `serve::root_only` accepts it. `tern remote install` calls it on the
/// system service's copy of Tern, the root self-update on what it staged.
///
/// # Errors
/// An entry could not be read or changed.
#[cfg(unix)]
pub(crate) fn make_root_only(path: &Path) -> io::Result<()> {
	use std::os::unix::fs::{PermissionsExt as _, lchown};
	let meta = fs::symlink_metadata(path)?;
	lchown(path, Some(0), Some(0))?;
	if meta.file_type().is_symlink() {
		return Ok(());
	}
	let mode = meta.permissions().mode() & 0o7777;
	if mode & 0o022 != 0 {
		fs::set_permissions(path, fs::Permissions::from_mode(mode & !0o022))?;
	}
	if meta.is_dir() {
		for entry in fs::read_dir(path)? {
			make_root_only(&entry?.path())?;
		}
	}
	Ok(())
}

/// Why a quitting window starts Tern again ([`relaunch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relaunch {
	/// The palette's Restart Tern: the same build, or one installed on the
	/// way out.
	Restart,
	/// Restart to Update: the new Tern knows it ([`restarted`]).
	Update,
}

/// Where the windows of the Tern a restart starts open ([`relaunch`]): on
/// Linux under Hyprland, the special workspace (a scratchpad, a drop-down
/// console) this process's windows are on; elsewhere, and for windows on
/// regular workspaces, where the system puts a new window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Place {
	/// The special workspace ([`hyprland::special_workspace`]).
	#[cfg(target_os = "linux")]
	workspace: Option<String>,
}

impl Place {
	/// Where this process's windows are now: ask while they are open (it
	/// asks the window manager).
	#[cfg_attr(
		not(target_os = "linux"),
		expect(clippy::missing_const_for_fn, reason = "only Linux asks the window manager")
	)]
	pub fn current() -> Self {
		Self {
			#[cfg(target_os = "linux")]
			workspace:                             hyprland::special_workspace(std::process::id()),
		}
	}
}

/// Starts Tern again, detached from this process (which then quits).
///
/// Once this process has exited ([`await_predecessor`]), its windows
/// attach to the session daemon as `windows` (this process's window keys,
/// the first window's first: [`restored_windows`]) and show what it keeps
/// for them, beside every window whose sessions it keeps with no window
/// showing them (the first window hears of those whatever its key). A
/// packaged Tern starts from where it is installed (the path
/// an update takes), a development build from its own executable.
///
/// A process starts Tern again once, however often it is asked: a window
/// that quits is replaced by one window. The new Tern is the only one that
/// opens it (the session daemon opens none), and it opens it only if no
/// other Tern this window started got there first ([`superseded`]). Its
/// windows open at `place`: a restart of windows on a Hyprland special
/// workspace has Hyprland start it there (`hyprland::exec_on`), else (or
/// when Hyprland refuses) this process starts it.
///
/// Starting a program can take seconds (Windows scans a new executable
/// before it runs): the window's quit calls this off the UI thread.
///
/// # Errors
/// An update relaunch of a Tern that doesn't update itself, or the process
/// could not start.
pub fn relaunch(why: Relaunch, windows: &[String], place: &Place) -> Result<(), String> {
	if RELAUNCHED.load(Ordering::Relaxed) {
		return Ok(());
	}
	let exe = match (&*INSTALLATION, why) {
		(Ok(install), _) => install.exe.clone(),
		(Err(reason), Relaunch::Update) => return Err(reason.clone()),
		(Err(_), Relaunch::Restart) => std::env::current_exe().map_err(|e| {
			stencil_i18n::tr!(
				"core.update.tern_can_t_find_itself_e",
				e = stencil_i18n::Arg::display(&e)
			)
		})?,
	};
	let mut command = Command::new(exe);
	// An automatic CPU fallback ends with a renderer picked in Settings, which
	// `STENCIL_GPU` would override.
	#[cfg(target_os = "linux")]
	if std::env::var_os(stencil_window::GPU_RETRY_ENV).is_some()
		&& crate::settings::Settings::saved_gpu().renderer != crate::settings::Renderer::Auto
	{
		command
			.env_remove("STENCIL_GPU")
			.env_remove(stencil_window::GPU_RETRY_ENV);
	}
	if why == Relaunch::Update {
		command.env(RESTARTED_ENV, "1");
	}
	if !windows.is_empty() {
		command.env(RESTART_WINDOWS_ENV, windows.join(","));
	}
	// Home, where launchers start Tern: on Linux any other directory is a
	// file manager's folder, which would get a tab beside the sessions the
	// relaunch reopens.
	command
		.current_dir(crate::session::home_dir())
		.env(RESTART_FROM_ENV, std::process::id().to_string())
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	#[cfg(target_os = "linux")]
	if let Some(workspace) = &place.workspace {
		let kept = [crate::settings::CONFIG_DIR_ENV, crate::daemon::SOCKET_ENV];
		match hyprland::exec_on(workspace, &command, &kept) {
			Ok(()) => {
				RELAUNCHED.store(true, Ordering::Relaxed);
				return Ok(());
			},
			Err(error) => tracing::warn!(
				%error,
				%workspace,
				"cannot have Hyprland start Tern on its workspace; starting it here"
			),
		}
	}
	#[cfg(not(target_os = "linux"))]
	let _ = place;
	#[cfg(unix)]
	{
		use std::os::unix::process::CommandExt as _;
		command.process_group(0);
		// SAFETY: `restore` is async-signal-safe. The new Tern finds (and
		// passes on to its shells) the user's open-file limit, not the one
		// this process raised to.
		unsafe { command.pre_exec(stencil_os::open_files::restore) };
	}
	// Responsible for itself, as Tern opened from the Dock is: this process
	// quits next, and the new Tern, its shells and a daemon it starts would
	// lose Tern's privacy permissions with it.
	#[cfg(target_os = "macos")]
	stencil_os::responsibility::disclaim(&mut command).map_err(|e| {
		stencil_i18n::tr!(
			"core.update.couldn_t_start_tern_again_e",
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	#[cfg(target_os = "macos")]
	let restart = bundle_restart::publish(Path::new(command.get_program()), why, windows);
	command.spawn().map_err(|e| {
		#[cfg(target_os = "macos")]
		if let Some(path) = restart {
			let _ = fs::remove_file(path);
		}
		stencil_i18n::tr!(
			"core.update.couldn_t_start_tern_again_e",
			e = stencil_i18n::Arg::display(&e)
		)
	})?;
	RELAUNCHED.store(true, Ordering::Relaxed);
	Ok(())
}

/// Remembers whether, and from which window, a restart started this
/// process.
///
/// Takes [`RESTARTED_ENV`], [`RESTART_FROM_ENV`] and
/// [`RESTART_WINDOWS_ENV`] out of its environment, so the daemon, windows
/// and shells it starts don't inherit them. `main` calls it first, before
/// any other thread runs.
pub fn take_restart_marker() {
	let from = std::env::var(RESTART_FROM_ENV)
		.ok()
		.and_then(|pid| pid.parse::<u32>().ok());
	if let Ok(windows) = std::env::var(RESTART_WINDOWS_ENV) {
		let _ = RESTARTED_WINDOWS.set(windows.split(',').map(str::to_owned).collect());
	}
	let restarted = std::env::var_os(RESTARTED_ENV).is_some();
	if restarted {
		RESTARTED.store(true, Ordering::Relaxed);
	}
	if restarted || from.is_some() {
		let _ = RESTARTED_FROM.set(from);
	}
	// SAFETY: `main` calls this before any other thread runs.
	unsafe {
		std::env::remove_var(RESTARTED_ENV);
		std::env::remove_var(RESTART_FROM_ENV);
		std::env::remove_var(RESTART_WINDOWS_ENV);
	}
}

/// The window keys of the windows whose restart started this process, the
/// first window's first ([`relaunch`]).
///
/// Its windows show them, taking each
/// as it is at the session daemon
/// ([`Session::restore_windows`](crate::session::Session::restore_windows)).
/// `None` for a Tern nobody restarted, or one an older build started.
pub fn restored_windows() -> Option<Vec<String>> {
	RESTARTED_WINDOWS.get().cloned()
}

/// Whether another Tern already took over for the window this process
/// restarted from, so this one must not open a window.
///
/// A window that starts Tern more than once (a build that let its quit run
/// twice) would otherwise be replaced by as many windows; of those, the
/// first to get here opens the window.
///
/// On macOS opening the bundle while the restart starts can race it
/// (`bundle_restart`). A claim that can't be made counts as won: a
/// missing window is worse than a doubled one.
pub fn superseded() -> bool {
	#[cfg(target_os = "macos")]
	if let Some(lost) = bundle_restart::superseded() {
		return lost;
	}
	let Some(from) = RESTARTED_FROM.get() else {
		return false;
	};
	let Ok(store) = Store::open() else {
		return false;
	};
	// A Tern an older build started names no window: all of those share one
	// claim.
	let key = from.map_or_else(|| String::from("legacy"), |pid| pid.to_string());
	!claim_restart(&store.dir, &key, SystemTime::now()).unwrap_or(true)
}

/// Launch Services can't see a program started by path until it checks
/// in. A Dock open during macOS's first scan of an update can thus start
/// a second Tern, without the restart environment. Give either one the
/// same window keys and the same claim before starting the first.
#[cfg(target_os = "macos")]
mod bundle_restart {
	use std::os::unix::fs::MetadataExt as _;

	use super::*;

	pub(super) const PREFIX: &str = "restart-bundle-";

	/// Launch Services names a normal instance after the bundle and its
	/// executable. A forced new instance (`open -n`) has an extra UUID.
	/// Don't guess when the name doesn't match.
	fn path(dir: &Path, exe: &Path, socket: &Path, service: Option<&str>) -> Option<PathBuf> {
		let bundle = crate::firstrun::bundle_of(exe)?;
		let app = fs::metadata(bundle).ok()?.ino();
		let bin = fs::metadata(exe).ok()?.ino();
		if let Some(service) = service
			&& service != format!("application.so.stencil.tern.{app}.{bin}")
		{
			return None;
		}
		let daemon = stencil_hash::stable_hash(socket.as_os_str().as_encoded_bytes());
		Some(dir.join(format!("{PREFIX}{app}-{bin}-{daemon:016x}")))
	}

	pub(super) fn publish(exe: &Path, why: Relaunch, windows: &[String]) -> Option<PathBuf> {
		let dir = Store::open().ok()?.dir;
		let path = path(&dir, exe, &crate::daemon::socket_path()?, None)?;
		share(&path, std::process::id(), why, windows).ok()?;
		Some(path)
	}

	fn share(path: &Path, from: u32, why: Relaunch, windows: &[String]) -> io::Result<()> {
		let tmp = path.with_extension(from.to_string());
		// Either restart can install on quit, but only Restart to Update
		// lets the new window replace an outdated daemon without asking.
		fs::write(&tmp, serde_json::to_vec(&(from, why == Relaunch::Update, windows))?)?;
		fs::rename(tmp, path)
	}

	struct Restart {
		file:      File,
		inode:     u64,
		published: SystemTime,
		pid:       u32,
		update:    bool,
		windows:   Vec<String>,
		dock:      bool,
	}

	impl Restart {
		fn read(path: &Path, from: Option<u32>) -> Option<Self> {
			let file = File::open(path).ok()?;
			let (pid, update, windows) = serde_json::from_reader(&file).ok()?;
			if from.is_some_and(|other| other != pid) {
				return None;
			}
			let metadata = file.metadata().ok()?;
			Some(Self {
				file,
				inode: metadata.ino(),
				published: metadata.modified().ok()?,
				pid,
				update,
				windows,
				dock: from.is_none(),
			})
		}

		/// Whether this launch won. A live winner counts at any age, but
		/// a stale claim must not turn away a reopen after a quit or crash.
		fn claim(&self, dir: &Path, now: SystemTime) -> Option<bool> {
			match self.file.try_lock() {
				Ok(()) => {},
				Err(fs::TryLockError::WouldBlock) => return Some(false),
				Err(fs::TryLockError::Error(_)) => return None,
			}
			if now.duration_since(self.published).ok()? >= CLAIM_FOR * 6 {
				return None;
			}
			// An unlocked file with a claim made since publication means the
			// winner has quit. A claim from a previous use of the pid doesn't.
			if self.dock
				&& let Ok(previous) = fs::metadata(dir.join(format!("restart-{}", self.pid)))
				&& previous.modified().ok()? >= self.published
			{
				return None;
			}
			claim_restart(dir, &self.pid.to_string(), now).ok()
		}
	}

	pub(super) fn superseded() -> Option<bool> {
		static CLAIM: OnceLock<File> = OnceLock::new();
		let (from, service) = match RESTARTED_FROM.get() {
			Some(Some(pid)) => (Some(*pid), None),
			None if std::env::args_os().nth(1).is_none() && !crate::view::world::typed() => {
				(None, Some(std::env::var("XPC_SERVICE_NAME").ok()?))
			},
			_ => return None,
		};
		let dir = Store::open().ok()?.dir;
		let path = path(
			&dir,
			&std::env::current_exe().ok()?,
			&crate::daemon::socket_path()?,
			service.as_deref(),
		)?;
		let restart = Restart::read(&path, from)?;
		// A Launch Services open can carry files or URLs as an Apple event,
		// not arguments. Listen before taking the lock so a losing launch
		// can already forward them. Each publication has its own inode.
		let instance = format!("tern-r{:x}", restart.inode);
		if !restart.dock {
			stencil_platform::claim_instance(&instance);
		}
		if !restart.claim(&dir, SystemTime::now())? {
			return Some(!restart.dock || !stencil_platform::single_instance(&instance, Vec::new()));
		}
		let _ = CLAIM.set(restart.file);
		if restart.dock {
			let _ = RESTARTED_FROM.set(Some(restart.pid));
			if !restart.windows.is_empty() {
				let _ = RESTARTED_WINDOWS.set(restart.windows);
			}
			RESTARTED.store(restart.update, Ordering::Relaxed);
		}
		Some(false)
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		fn opens_once(why: Relaunch, first: Option<u32>, second: Option<u32>) {
			let tmp = tempfile::tempdir().expect("tmp");
			let dir = tmp.path();
			let path = dir.join("restart-bundle");
			let keys = [String::new(), String::from("7")];
			File::create(dir.join("restart-41"))
				.and_then(|old| old.set_modified(UNIX_EPOCH))
				.expect("old claim from a recycled pid");
			share(&path, 41, why, &keys).expect("publish");
			let now = SystemTime::now();
			let owner = Restart::read(&path, first).expect("first launch");
			assert_eq!(owner.claim(dir, now), Some(true));
			assert_eq!(owner.pid, 41);
			assert_eq!(owner.windows, keys);
			assert_eq!(owner.update, why == Relaunch::Update);
			let claim = |from, at| {
				let launch = Restart::read(&path, from)?;
				let result = launch.claim(dir, at);
				if result.is_none() {
					launch.file.unlock().expect("unlock stale claim");
				}
				result
			};
			assert_eq!(claim(second, now), Some(false));
			assert_eq!(claim(second, now + CLAIM_FOR * 7), Some(false));
			// No claim on a restart from another process.
			assert!(claim(Some(42), now).is_none());
			// As when the winner exits. Closing its file isn't enough here: a
			// program another test is just starting still has it open.
			owner.file.unlock().expect("unlock");
			// Reopening after a crash, even straight away, is a fresh launch.
			assert!(claim(None, now).is_none());
			assert!(claim(None, now + CLAIM_FOR * 2).is_none());
		}

		#[test]
		fn dock_open_wins_the_update_restart() {
			opens_once(Relaunch::Update, None, Some(41));
		}

		#[test]
		fn update_restart_beats_the_dock_open() {
			opens_once(Relaunch::Update, Some(41), None);
		}

		#[test]
		fn a_plain_restart_keeps_the_daemon_question_in_either_order() {
			opens_once(Relaunch::Restart, None, Some(41));
			opens_once(Relaunch::Restart, Some(41), None);
		}

		#[test]
		fn only_an_ordinary_open_of_the_updated_bundle_shares_its_restart() {
			let tmp = tempfile::tempdir().expect("tmp");
			let dir = tmp.path();
			let bundle = dir.join("Tern.app");
			let exe = bundle.join("Contents/MacOS/tern");
			fs::create_dir_all(exe.parent().expect("folder")).expect("bundle");
			fs::write(&exe, "update").expect("executable");
			let service = format!(
				"application.so.stencil.tern.{}.{}",
				fs::metadata(&bundle).expect("app").ino(),
				fs::metadata(&exe).expect("exe").ino()
			);
			let socket = dir.join("daemon.sock");
			let restart = path(dir, &exe, &socket, None).expect("restart");
			share(&restart, 41, Relaunch::Update, &[]).expect("publish");
			let open =
				|socket: &Path, name: &str| Restart::read(&path(dir, &exe, socket, Some(name))?, None);
			assert!(open(&socket, &format!("{service}.new-instance")).is_none());
			assert!(open(&dir.join("other.sock"), &service).is_none());
			let now = SystemTime::now();
			let later = now + CLAIM_FOR * 7;
			let stale = Restart::read(&restart, None).expect("unclaimed");
			assert!(stale.claim(dir, later).is_none());
			stale.file.unlock().expect("unlock");
			let owner = open(&socket, &service).expect("ordinary open");
			assert_eq!(owner.claim(dir, now), Some(true));
			// Another restart sweeping old claims must leave the live one.
			assert!(claim_restart(dir, "42", later).expect("sweep"));
			let child = Restart::read(&restart, Some(41)).expect("live winner");
			assert_eq!(child.claim(dir, later), Some(false));
		}
	}
}

/// Waits, up to [`PREDECESSOR_EXIT`], for the Tern that restarted into this
/// process to exit.
///
/// So it is done with its windows (their unsaved text journaled, their
/// connections to the session daemon closing) before this one shows them.
///
/// The key each window takes does not hang on it: that Tern names its
/// windows' keys ([`restored_windows`]), which this one's windows take as
/// they are even while the daemon has yet to see the old connections end
/// (a launch asking afresh for a key another window shows would get a key
/// of its own). A Tern nobody restarted, or one an older build started
/// (which names no process), opens at once; one whose predecessor outlives
/// the wait opens anyway.
///
/// Returns whether that Tern is gone (or there was none), so this one may
/// take over its launches (`view::world::hand_over`); else it does once
/// that one exits ([`after_predecessor`]).
pub fn await_predecessor() -> bool {
	let Some(&Some(pid)) = RESTARTED_FROM.get() else {
		return true;
	};
	let _span = tracing::debug_span!("update_await_predecessor", pid).entered();
	let gone = stencil_os::process::exited_within(pid, PREDECESSOR_EXIT);
	if !gone {
		tracing::warn!(pid, "the Tern this restart replaces is still running");
	}
	gone
}

/// Runs `then` on a thread of its own once the Tern that restarted into
/// this process has exited, however long that takes after
/// [`await_predecessor`] gave up waiting (at once for a Tern nobody
/// restarted).
pub fn after_predecessor(then: impl FnOnce() + Send + 'static) {
	let Some(&Some(pid)) = RESTARTED_FROM.get() else {
		then();
		return;
	};
	let spawned = stencil_thread::Builder::new("tern-predecessor", stencil_thread::Qos::Background)
		.spawn(move || {
			while !stencil_os::process::exited_within(pid, Duration::from_hours(1)) {}
			tracing::info!(pid, "the Tern this restart replaces exited");
			then();
		});
	if let Err(error) = spawned {
		tracing::warn!(error = %error, "cannot wait for the Tern this restart replaces");
	}
}

/// Claims the restart `key` names in `dir` at `now`: true for the first
/// claimer, false for the rest while the claim holds ([`CLAIM_FOR`]). Claims
/// made long ago are swept.
fn claim_restart(dir: &Path, key: &str, now: SystemTime) -> io::Result<bool> {
	const PREFIX: &str = "restart-";
	let age = |path: &Path| {
		fs::metadata(path)
			.and_then(|m| m.modified())
			.ok()
			.and_then(|at| now.duration_since(at).ok())
			.unwrap_or_default()
	};
	for entry in fs::read_dir(dir)?.flatten() {
		let path = entry.path();
		let name = entry.file_name();
		let name = name.to_string_lossy();
		if name.starts_with(PREFIX) && age(&path) >= CLAIM_FOR * 6 {
			#[cfg(target_os = "macos")]
			if name.starts_with(bundle_restart::PREFIX)
				&& let Ok(file) = File::open(&path)
				&& file.try_lock().is_err()
			{
				continue;
			}
			let _ = fs::remove_file(path);
		}
	}
	let claim = dir.join(format!("{PREFIX}{key}"));
	let create = || File::create_new(&claim);
	match create() {
		Ok(_) => Ok(true),
		Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
			if age(&claim) < CLAIM_FOR {
				return Ok(false);
			}
			// A claim from an earlier restart: this one replaces it, unless a
			// duplicate of this restart got there first.
			fs::remove_file(&claim)?;
			match create() {
				Ok(_) => Ok(true),
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
				Err(e) => Err(e),
			}
		},
		Err(e) => Err(e),
	}
}

/// Whether Restart to Update started this process: true once, for the
/// first question it answers.
pub fn restarted() -> bool {
	RESTARTED.swap(false, Ordering::Relaxed)
}

/// Finds the installation early (the path changes once an install renames
/// the executable aside).
pub fn locate() {
	LazyLock::force(&INSTALLATION);
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;

	#[cfg(unix)]
	#[test]
	fn locate_follows_a_command_line_symlink_to_the_bundle() {
		use std::os::unix::fs::symlink;

		let tmp = tempfile::tempdir().expect("tmp");
		let dir = tmp.path();
		let exe = if cfg!(target_os = "macos") {
			dir.join("Tern.app/Contents/MacOS/tern")
		} else {
			dir.join("bin/tern")
		};
		fs::create_dir_all(exe.parent().expect("folder")).expect("dirs");
		fs::write(&exe, "exe").expect("exe");
		let link = dir.join("local/bin/tern");
		fs::create_dir_all(link.parent().expect("folder")).expect("link folder");
		symlink(&exe, &link).expect("link");
		let install = Install::locate(&link).expect("the installation the link runs");
		assert_eq!(install.exe, exe.canonicalize().expect("canonical"));
	}

	fn release(id: &str, commit: &str) -> Release {
		Release {
			id:         id.to_owned(),
			version:    String::from("0.1.0"),
			commit:     commit.to_owned(),
			created_at: String::from("2026-09-30T12:00:00Z"),
		}
	}

	#[test]
	fn offers_refuse_paths_and_missing_checksums() {
		let body = |id: &str, name: &str, sha: &str| {
			format!(
				r#"{{"build":{{"id":"{id}","product":"tern","version":"0.1.0","commit":"abcdef0123","created_at":"2026-09-30T12:00:00Z","files":[]}},"file":{{"name":"{name}","platform":"macos","arch":"arm64","size":3,"sha256":"{sha}"}},"download":"https://r2/x"}}"#
			)
		};
		let sha = "A".repeat(64);
		let offer = parse_offer(
			body("20260930-120000-abcdef0", "Tern-0.1.0-macos-arm64.zip", &sha).as_bytes(),
		)
		.expect("offer");
		assert_eq!(offer.sha256, "a".repeat(64));
		assert_eq!(offer.release.label(), "0.1.0 (abcdef0)");
		assert!(parse_offer(body("../x", "a.zip", &sha).as_bytes()).is_err());
		assert!(parse_offer(body("id", "../../a.zip", &sha).as_bytes()).is_err());
		assert!(parse_offer(body("id", ".hidden", &sha).as_bytes()).is_err());
		assert!(parse_offer(body("id", "a.zip", "abc").as_bytes()).is_err());
	}

	/// Elsewhere than macOS (where entries trade places instead) each old
	/// entry is set aside beside the installation.
	#[cfg(not(target_os = "macos"))]
	#[test]
	fn swap_installs_every_entry_or_none() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (staged, dir) = (tmp.path().join("staged"), tmp.path().join("app"));
		let read = |name: &str| fs::read_to_string(dir.join(name)).expect("read");
		fs::create_dir_all(&staged).expect("mkdir");
		fs::create_dir_all(&dir).expect("mkdir");
		for name in ["tern", "conpty.dll"] {
			fs::write(staged.join(name), "new").expect("write");
			fs::write(dir.join(name), "old").expect("write");
		}
		let pairs = vec![
			(staged.join("conpty.dll"), dir.join("conpty.dll")),
			(staged.join("tern"), dir.join("tern")),
		];
		swap(&pairs, 7).expect("swap");
		assert_eq!(read("tern"), "new");
		assert_eq!(read("conpty.dll"), "new");
		assert_eq!(read(".tern.old-7"), "old");

		// A staged entry missing halfway: the first one goes back.
		fs::write(staged.join("conpty.dll"), "newer").expect("write");
		let pairs = vec![
			(staged.join("conpty.dll"), dir.join("conpty.dll")),
			(staged.join("missing"), dir.join("tern")),
		];
		assert!(swap(&pairs, 8).is_err());
		assert_eq!(read("conpty.dll"), "new");
		assert_eq!(read("tern"), "new");
	}

	/// A bundle `name` in `dir` whose executable holds `text`.
	#[cfg(target_os = "macos")]
	fn bundle(dir: &Path, name: &str, text: &str) -> PathBuf {
		let app = dir.join(name);
		let exe = app.join("Contents/MacOS/tern");
		fs::create_dir_all(exe.parent().expect("parent")).expect("mkdir");
		fs::write(&exe, text).expect("write");
		app
	}

	/// What `dir` holds, by name.
	#[cfg(target_os = "macos")]
	fn names(dir: &Path) -> Vec<String> {
		let mut names: Vec<_> = fs::read_dir(dir)
			.expect("read")
			.map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
			.collect();
		names.sort();
		names
	}

	/// macOS: the staged bundle and the installed one trade places, so
	/// nothing is ever set aside in the installation's folder (where a moment
	/// without the bundle has `LaunchServices` post Tern as uninstalled); the
	/// old bundle ends up hidden where the staged one was.
	#[cfg(target_os = "macos")]
	#[test]
	fn a_bundle_trades_places_with_the_installed_one() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (root, apps) = (tmp.path().join("updates/build/root"), tmp.path().join("Applications"));
		let staged = bundle(&root, "Tern.app", "new");
		let installed = bundle(&apps, "Tern.app", "old");
		swap(&[(staged, installed.clone())], 7).expect("swap");
		let read = |app: &Path| fs::read_to_string(app.join("Contents/MacOS/tern")).expect("read");
		assert_eq!(read(&installed), "new");
		assert_eq!(names(&apps), ["Tern.app"]);
		assert_eq!(names(&root), [".Tern.app.old-7"]);
		assert_eq!(read(&root.join(".Tern.app.old-7")), "old");
	}

	/// macOS: an entry failing halfway trades the ones before back, each
	/// staged again (the build stays ready).
	#[cfg(target_os = "macos")]
	#[test]
	fn a_failed_swap_trades_every_bundle_back() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (root, apps) = (tmp.path().join("root"), tmp.path().join("Applications"));
		let staged = bundle(&root, "a.app", "new");
		let first = bundle(&apps, "a.app", "old");
		let second = bundle(&apps, "b.app", "old");
		let pairs = vec![(staged.clone(), first.clone()), (root.join("missing.app"), second)];
		assert!(swap(&pairs, 8).is_err());
		let read = |app: &Path| fs::read_to_string(app.join("Contents/MacOS/tern")).expect("read");
		assert_eq!(read(&first), "old");
		assert_eq!(read(&staged), "new");
		assert_eq!(names(&root), ["a.app"]);
		assert_eq!(names(&apps), ["a.app", "b.app"]);
	}

	/// macOS: the bundle kept to go back to is hidden from `LaunchServices`,
	/// also one an earlier Tern kept visible, and going back installs it
	/// under the installed bundle's own name.
	#[cfg(target_os = "macos")]
	#[test]
	fn a_kept_bundle_is_hidden_until_going_back_installs_it() {
		let tmp = tempfile::tempdir().expect("tmp");
		let apps = tmp.path().join("Applications");
		let exe = bundle(&apps, "Tern.app", "old").join("Contents/MacOS/tern");
		let install = Install {
			dir:    apps.clone(),
			exe:    exe.clone(),
			bundle: Some(String::from("Tern.app")),
		};
		let store = Store { dir: tmp.path().join("updates") };
		let installed = |release: Release| {
			let stamp = Stamp::of(&exe).expect("stamp");
			Some(Installed { release, stamp })
		};
		let old = release("a", "aaaaaaaaaa");
		let before = Shared { installed: installed(old.clone()), ..Shared::default() };
		let previous = keep(&install, &store, &before, 7).expect("kept");
		let root = store.kept_root(&previous.folder);
		assert_eq!(names(&root), [".Tern.app"]);

		fs::rename(root.join(".Tern.app"), root.join("Tern.app")).expect("rename");
		store.hide_kept(&previous.folder);
		assert_eq!(names(&root), [".Tern.app"]);

		// A new bundle, not a write in place: the kept files are hard links.
		fs::remove_dir_all(&apps).expect("rm");
		bundle(&apps, "Tern.app", "new");
		store
			.save(&Shared {
				installed: installed(release("b", "bbbbbbbbbb")),
				previous: Some(previous),
				..Shared::default()
			})
			.expect("save");
		assert_eq!(go_back_to(&install, &store).expect("go back"), old);
		assert_eq!(fs::read_to_string(&exe).expect("exe"), "old");
		assert_eq!(names(&apps), ["Tern.app"]);
	}

	#[test]
	fn sweep_deletes_only_what_installs_set_aside() {
		let tmp = tempfile::tempdir().expect("tmp");
		let dir = tmp.path();
		for name in
			["tern", ".tern.old-1", ".tern.new-2", ".ternx.old-1", ".LICENSE.old-1", "notes.txt"]
		{
			fs::write(dir.join(name), "").expect("write");
		}
		let install = Install { dir: dir.to_path_buf(), exe: dir.join("tern"), bundle: None };
		install.sweep();
		let mut left: Vec<_> = fs::read_dir(dir)
			.expect("read")
			.map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
			.collect();
		left.sort();
		assert_eq!(left, [".ternx.old-1", "notes.txt", "tern"]);
	}

	/// An updater starting while an install is under way (the window that
	/// started it closed, and another took the updater over) leaves what
	/// the install set aside, its way back, until the install is done.
	#[test]
	fn a_starting_updater_sweeps_only_once_an_install_under_way_is_done() {
		let tmp = tempfile::tempdir().expect("tmp");
		let dir = tmp.path().join("bin");
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&dir).expect("bin");
		fs::create_dir_all(&store.dir).expect("updates");
		let aside = dir.join(".tern.old-1");
		for path in [&dir.join("tern"), &aside] {
			fs::write(path, "").expect("write");
		}
		let install = Install { dir: dir.clone(), exe: dir.join("tern"), bundle: None };
		let installing = store.state_lock().expect("the install's lock");
		let (started, starts) = flume::bounded(0);
		std::thread::scope(|scope| {
			let sweeper = stencil_thread::Builder::new("test-sweep", stencil_thread::Qos::User)
				.spawn_scoped(scope, || {
					started.send(()).expect("started");
					drop(sweep_idle(&install, &store));
				})
				.expect("spawn sweeper");
			starts.recv().expect("started");
			std::thread::sleep(Duration::from_millis(100));
			assert!(aside.exists(), "kept while the install holds the lock");
			drop(installing);
			sweeper.join().expect("swept");
		});
		assert!(!aside.exists(), "swept once the install is done");
	}

	/// A folder install in `<tmp>/bin` of an executable "old" and an
	/// unpacked package in `<tmp>/root` whose executable and notices hold
	/// "new".
	fn notices_case(tmp: &Path) -> (Install, PathBuf) {
		let (root, dir) = (tmp.join("root"), tmp.join("bin"));
		fs::create_dir_all(root.join("tern")).expect("mkdir");
		fs::create_dir_all(&dir).expect("mkdir");
		for name in [PACKAGED_EXE, LICENSE, THIRD_PARTY_NOTICES] {
			fs::write(root.join("tern").join(name), "new").expect("write");
		}
		fs::write(dir.join("tern"), "old").expect("write");
		(Install { exe: dir.join("tern"), dir, bundle: None }, root)
	}

	#[test]
	fn an_install_without_tern_notices_gets_none_and_keeps_its_license() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (install, root) = notices_case(tmp.path());
		let read = |name: &str| fs::read_to_string(install.dir.join(name)).expect("read");
		fs::write(install.dir.join(LICENSE), "another program's").expect("write");
		fs::write(install.dir.join(THIRD_PARTY_NOTICES), "OTHER NOTICES\n").expect("write");
		let pairs = install.entries(&root).expect("entries");
		assert_eq!(pairs, [(root.join("tern").join(PACKAGED_EXE), install.exe.clone())]);
		swap(&pairs, 3).expect("swap");
		assert_eq!(read("tern"), "new");
		assert_eq!(read(LICENSE), "another program's");
		assert_eq!(read(THIRD_PARTY_NOTICES), "OTHER NOTICES\n");
		fs::write(install.dir.join(THIRD_PARTY_NOTICES), "TERN THIRD-PARTY NOTICESX\n")
			.expect("write");
		assert!(!install.keeps_notices(), "the header line, not a prefix of it");
	}

	#[test]
	fn an_install_with_tern_notices_gets_them_replaced() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (install, root) = notices_case(tmp.path());
		let read = |name: &str| fs::read_to_string(install.dir.join(name)).expect("read");
		fs::write(install.dir.join(LICENSE), "old").expect("write");
		let notices = "TERN THIRD-PARTY NOTICES\r\n========================\r\n";
		fs::write(install.dir.join(THIRD_PARTY_NOTICES), notices).expect("write");
		let pairs = install.entries(&root).expect("entries");
		assert_eq!(pairs.len(), 3);
		swap(&pairs, 4).expect("swap");
		for name in ["tern", LICENSE, THIRD_PARTY_NOTICES] {
			assert_eq!(read(name), "new", "{name}");
		}
	}

	#[test]
	fn a_tree_patch_leaves_out_the_notices_an_install_lacks() {
		use serde_json::json;
		use tree::tests::{container, file};
		let tmp = tempfile::tempdir().expect("tmp");
		let (install, _) = notices_case(tmp.path());
		let exe = format!("tern/{PACKAGED_EXE}");
		let entries = json!([
			{ "path": "tern", "type": "dir", "mode": 0o755 },
			file(&exe, b"old", Some((&exe, b"old")), None),
			file("tern/LICENSE", b"license", Some(("tern/LICENSE", b"license")), None),
			file(
				"tern/THIRD-PARTY-NOTICES.txt",
				b"notices",
				Some(("tern/THIRD-PARTY-NOTICES.txt", b"notices")),
				None,
			),
		]);
		let patch = tmp.path().join("patch");
		fs::write(&patch, container(&entries, &[])).expect("write");
		let apply = |root: &Path, keep: &dyn Fn(&str) -> bool| {
			fs::create_dir(root).expect("mkdir");
			tree::reconstruct(
				&patch,
				&tree::tests::digest_at(&patch),
				&|p| install.source(p),
				keep,
				root,
				&mut |_, _| {},
			)
		};
		assert!(apply(&tmp.path().join("all"), &|_| true).is_err(), "the install lacks them");
		let root = tmp.path().join("kept");
		apply(&root, &install.patch_keeps()).expect("reconstruct");
		let pairs = install.entries(&root).expect("entries");
		assert_eq!(pairs, [(root.join(&exe), install.exe.clone())]);
		assert!(!root.join("tern/LICENSE").exists());
	}

	/// A package of `exe_text` for this platform: the archive's name and
	/// bytes, and the installation it updates in `dir` (holding "old").
	#[cfg(unix)]
	pub fn package(tmp: &Path, exe_text: &str) -> (String, Vec<u8>, Install) {
		use std::os::unix::fs::PermissionsExt as _;
		let (pkg, dir) = (tmp.join("pkg"), tmp.join("installed"));
		let tool = |program: &str, args: &[&str]| {
			let ok = Command::new(program)
				.args(args)
				.current_dir(tmp)
				.status()
				.expect("tool")
				.success();
			assert!(ok, "{program} {args:?}");
		};
		let write_exe = |path: &Path, text: &str| {
			fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
			fs::write(path, text).expect("write");
			fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
		};
		if cfg!(target_os = "macos") {
			write_exe(&pkg.join("tern.app/Contents/MacOS/tern"), exe_text);
			write_exe(&dir.join("Tern.app/Contents/MacOS/tern"), "old");
			tool("/usr/bin/ditto", &["-c", "-k", "--keepParent", "pkg/tern.app", "pkg.zip"]);
			let exe = dir.join("Tern.app/Contents/MacOS/tern");
			let bytes = fs::read(tmp.join("pkg.zip")).expect("zip");
			(format!("Tern-0.1.0-{}.zip", target()), bytes, Install::of(&exe).expect("bundle"))
		} else {
			write_exe(&pkg.join("tern/tern"), exe_text);
			write_exe(&dir.join("tern"), "old");
			tool("tar", &["-C", "pkg", "-czf", "pkg.tar.gz", "tern"]);
			let bytes = fs::read(tmp.join("pkg.tar.gz")).expect("tar");
			(
				format!("Tern-0.1.0-{}.tar.gz", target()),
				bytes,
				Install::of(&dir.join("tern")).expect("folder"),
			)
		}
	}

	/// Serves `latest` (to anyone) and the archive `bytes` at
	/// `/files/<name>` on the loopback; counts the downloads.
	#[cfg(unix)]
	pub fn serve(
		name: &str,
		bytes: Vec<u8>,
		sha256: &str,
	) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
		let index = serve_index(name, bytes, sha256, None);
		(index.base, index.downloads)
	}

	/// A build index on the loopback ([`serve_index`]).
	#[cfg(unix)]
	struct Index {
		base:      String,
		/// The build's signed manifest and its signature are served.
		signed:    std::sync::Arc<std::sync::atomic::AtomicBool>,
		/// The manifest served, its signature made over it as it was first
		/// (or last [`Index::sign`]ed).
		manifest:  std::sync::Arc<parking_lot::Mutex<Vec<u8>>>,
		/// The signature served.
		signature: std::sync::Arc<parking_lot::Mutex<Vec<u8>>>,
		/// Archive downloads.
		downloads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
		/// Patch downloads.
		patches:   std::sync::Arc<std::sync::atomic::AtomicUsize>,
		/// The query strings `latest` was asked with.
		queries:   std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
		/// `latest` answers without the patch, saying it is pending.
		pending:   std::sync::Arc<std::sync::atomic::AtomicBool>,
		/// The API paths asked for (`latest` and `versions`), in order.
		asked:     std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
		/// The `Authorization` header of each `latest` request, in order.
		bearers:   std::sync::Arc<parking_lot::Mutex<Vec<Option<String>>>>,
	}

	#[cfg(unix)]
	impl Index {
		/// Serves `manifest` signed with the test key.
		fn sign(&self, manifest: Vec<u8>) {
			*self.signature.lock() = crate::signed::tests::sign(&manifest);
			*self.manifest.lock() = manifest;
		}
	}

	/// The manifest line of the signed tree of this platform's [`package`]
	/// of "new": what [`package_patch`] from "old" makes.
	#[cfg(unix)]
	fn tree_line() -> String {
		let digest = tree::tests::digest_of(&package_patch(b"old", None));
		format!("tree {digest} {}\n", target())
	}

	/// [`serve`], with `patch` (its bytes and the SHA-256 the answer
	/// claims) as the answer's tree patch at `/patches/p`. The build is
	/// signed with the test key: its manifest lists the archive for this
	/// target as the answer does and the tree of the package of "new"
	/// ([`tree_line`]).
	#[cfg(unix)]
	fn serve_index(
		name: &str,
		bytes: Vec<u8>,
		sha256: &str,
		patch: Option<(Vec<u8>, String)>,
	) -> Index {
		use std::{
			io::BufRead as _,
			net::TcpListener,
			sync::{Arc, atomic::Ordering},
		};
		let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
		let base = format!("http://{}", listener.local_addr().expect("addr"));
		let patch_json = patch.as_ref().map_or_default(|(bytes, sha256)| {
			format!(
				r#","patch":{{"format":"tree","from":"20260901-120000-0123456","from_sha256":"{}","size":{},"sha256":"{sha256}","url":"{base}/patches/p"}}"#,
				"0".repeat(64),
				bytes.len()
			)
		});
		let answer = |extra: &str| {
			format!(
				r#"{{"build":{{"id":"20260930-120000-abcdef0","version":"0.1.0","commit":"abcdef0123456789","created_at":"2026-09-30T12:00:00Z"}},"file":{{"name":"{name}","size":{},"sha256":"{sha256}"}},"download":"{base}/files/{name}"{extra}}}"#,
				bytes.len()
			)
		};
		let (latest, latest_pending) = (answer(&patch_json), answer(r#","patch_pending":true"#));
		let patch = patch.map_or_default(|(bytes, _)| bytes);
		let mut manifest = crate::signed::tests::manifest("tern", "0.1.0", "stable", &[(
			name,
			target(),
			bytes.len() as u64,
			sha256,
		)]);
		manifest.extend_from_slice(tree_line().as_bytes());
		let signature = crate::signed::tests::sign(&manifest);
		let index = Index {
			signed: std::sync::Arc::new(true.into()),
			manifest: std::sync::Arc::new(parking_lot::Mutex::new(manifest)),
			signature: std::sync::Arc::new(parking_lot::Mutex::new(signature)),
			base,
			downloads: Arc::default(),
			patches: Arc::default(),
			queries: Arc::default(),
			pending: Arc::default(),
			asked: Arc::default(),
			bearers: Arc::default(),
		};
		let pending = Arc::clone(&index.pending);
		let bearers = Arc::clone(&index.bearers);
		let counter = Arc::clone(&index.downloads);
		let patches = Arc::clone(&index.patches);
		let queries = Arc::clone(&index.queries);
		let asked = Arc::clone(&index.asked);
		let (signed, manifest) = (Arc::clone(&index.signed), Arc::clone(&index.manifest));
		let signature = Arc::clone(&index.signature);
		stencil_thread::Builder::new("fake-update-index", stencil_thread::Qos::User)
			.spawn(move || {
				for stream in listener.incoming().flatten() {
					let mut reader = io::BufReader::new(&stream);
					let (mut line, mut head) = (String::new(), String::new());
					while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
						head.push_str(&line);
						line.clear();
					}
					let path = head
						.split_whitespace()
						.nth(1)
						.unwrap_or_default()
						.to_owned();
					if path.starts_with("/api/") {
						asked.lock().push(
							path
								.split_once('?')
								.map_or(path.as_str(), |(p, _)| p)
								.to_owned(),
						);
					}
					// Exactly the version every answer names, 0.1.0, is published.
					let (status, body) = if path.starts_with("/api/products/tern/versions/0.1.0/") {
						("200 OK", latest.clone().into_bytes())
					} else if path == "/web/tern/0.1.0/tern-build-manifest.txt" {
						let _ = (&stream).write_all(
							b"HTTP/1.1 302 Found\r\nLocation: manifest.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
						);
						continue;
					} else if path == "/web/tern/0.1.0/manifest.txt" {
						if signed.load(Ordering::SeqCst) {
							("200 OK", manifest.lock().clone())
						} else {
							("404 Not Found", Vec::new())
						}
					} else if path == "/web/tern/0.1.0/tern-build-manifest.txt.sig" {
						if signed.load(Ordering::SeqCst) {
							("200 OK", signature.lock().clone())
						} else {
							("404 Not Found", Vec::new())
						}
					} else if path.starts_with("/api/products/tern/latest/") {
						queries
							.lock()
							.push(path.split_once('?').map_or_default(|(_, q)| q.to_owned()));
						bearers.lock().push(head.lines().find_map(|line| {
							let (name, value) = line.split_once(':')?;
							name
								.eq_ignore_ascii_case("authorization")
								.then(|| value.trim().to_owned())
						}));
						let body = if pending.load(Ordering::SeqCst) {
							&latest_pending
						} else {
							&latest
						};
						("200 OK", body.clone().into_bytes())
					} else if path.starts_with("/files/") {
						counter.fetch_add(1, Ordering::SeqCst);
						("200 OK", bytes.clone())
					} else if path == "/patches/p" {
						patches.fetch_add(1, Ordering::SeqCst);
						("200 OK", patch.clone())
					} else {
						("404 Not Found", Vec::new())
					};
					let mut out = &stream;
					let _ = write!(
						out,
						"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
						body.len()
					);
					let _ = out.write_all(&body);
				}
			})
			.expect("spawn");
		index
	}

	#[cfg(unix)]
	#[test]
	fn a_check_downloads_verifies_unpacks_and_installs_the_new_build() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let index = serve_index(&name, bytes, &sha, None);
		let (base, downloads) = (index.base.clone(), std::sync::Arc::clone(&index.downloads));
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");

		// Signed out, the check asks without a token, and gets the build.
		let mut seen = Vec::new();
		let status = check(&base, &Access::signed_out(), &install, &store, &mut |s| seen.push(s));
		assert_eq!(*index.bearers.lock(), [None]);
		let release = release("20260930-120000-abcdef0", "abcdef0123456789");
		assert_eq!(status, Status::Ready(release.clone()));
		assert!(
			seen
				.iter()
				.any(|s| matches!(s, Status::Downloading { received, total, .. } if received == total))
		);
		assert!(store.load().checked > 0);
		// Ready already: the next check downloads nothing. Signed in, it
		// carries the account's token.
		check(&base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(downloads.load(Ordering::SeqCst), 1);
		assert_eq!(index.bearers.lock().last(), Some(&Some(String::from("Bearer good"))));

		assert_eq!(install_ready(&install, &store).expect("install"), Some(release.clone()));
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
		assert_eq!(settled(&store, &install, &store.load()), Status::Installed(release));
		assert_eq!(install_ready(&install, &store).expect("again"), None);
		assert!(!store.build_dir("20260930-120000-abcdef0").exists());
		// On macOS the old bundle went with the staging folder, never set
		// aside in the installation's; elsewhere the old build waits aside for
		// the next start's sweep, which leaves only the new one.
		if cfg!(target_os = "macos") {
			assert_eq!(fs::read_dir(&install.dir).expect("dir").count(), 1);
		}
		install.sweep();
		assert_eq!(fs::read_dir(&install.dir).expect("dir").count(), 1);
	}

	/// With Update automatically off a quit leaves the downloaded build
	/// ready, for Restart to Update to install without downloading it
	/// again; on, the quit installs it.
	#[cfg(unix)]
	#[test]
	fn a_quit_installs_the_ready_build_only_with_automatic_updates_on() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let (base, downloads) = serve(&name, bytes, &sha);
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		let release = release("20260930-120000-abcdef0", "abcdef0123456789");
		let status = check(&base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(status, Status::Ready(release.clone()));

		assert_eq!(install_quitting(&install, &store, false).expect("off"), None);
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "old", "off");
		assert_eq!(store.load().ready, Some(release.clone()), "still ready");
		assert_eq!(settled(&store, &install, &store.load()), Status::Ready(release.clone()));
		// Ready already: a check after the quit downloads nothing.
		check(&base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(downloads.load(Ordering::SeqCst), 1);

		assert_eq!(install_quitting(&install, &store, true).expect("on"), Some(release));
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new", "on");
		assert_eq!(store.load().ready, None);
	}

	/// An install keeps the build it replaces; going back swaps that build in
	/// again, once, and checks pass over the build it left while that is
	/// still the newest.
	#[cfg(unix)]
	#[test]
	fn going_back_reinstalls_the_kept_build_and_skips_the_one_it_left() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let (base, downloads) = serve(&name, bytes, &sha);
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		// An earlier update installed the build on disk ("old").
		let old = release("20260901-120000-0123456", "0123456789abcdef");
		let stamp = Stamp::of(&install.exe).expect("stamp");
		let installed = Installed { release: old.clone(), stamp };
		store
			.save(&Shared { installed: Some(installed), ..Shared::default() })
			.expect("save");
		assert_eq!(back(&store, &install, &store.load()), Back::default(), "nothing kept yet");

		let new = release("20260930-120000-abcdef0", "abcdef0123456789");
		check(&base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(install_ready(&install, &store).expect("install"), Some(new.clone()));
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
		assert_eq!(back(&store, &install, &store.load()), Back {
			previous: Some(old.clone()),
			skipped:  None,
		});

		assert_eq!(go_back_to(&install, &store).expect("go back"), old);
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "old");
		assert_eq!(store.load().installed.map(|i| i.release), Some(old));
		assert_eq!(back(&store, &install, &store.load()), Back {
			previous: None,
			skipped:  Some(new),
		});
		assert!(go_back_to(&install, &store).is_err(), "one step back only");
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "old");
		// The build it left is still the newest: no check downloads it again.
		check(&base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(downloads.load(Ordering::SeqCst), 1);
		assert_eq!(store.load().ready, None);
	}

	/// The way back is offered only to the installation it was kept for,
	/// while its files are kept and the build that replaced it is on disk.
	#[cfg(unix)]
	#[test]
	fn the_way_back_holds_only_while_the_build_it_left_is_on_disk() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (_, _, install) = package(tmp.path(), "new");
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(store.kept_root("1")).expect("mkdir");
		let previous = Previous {
			release: release("a", "aaaaaaaaaa"),
			folder:  String::from("1"),
			exe:     install.exe.clone(),
		};
		let stamp = Stamp::of(&install.exe).expect("stamp");
		let shared = Shared {
			installed: Some(Installed { release: release("b", "bbbbbbbbbb"), stamp }),
			previous: Some(previous.clone()),
			..Shared::default()
		};
		assert_eq!(way_back(&store, &install, &shared), Some(&previous));
		let other = Install { exe: tmp.path().join("elsewhere/tern"), ..install.clone() };
		assert_eq!(way_back(&store, &other, &shared), None, "another installation");
		fs::remove_dir_all(store.kept()).expect("rm");
		assert_eq!(way_back(&store, &install, &shared), None, "its files gone");
		fs::create_dir_all(store.kept_root("1")).expect("mkdir");
		fs::write(&install.exe, "reinstalled").expect("write");
		assert_eq!(way_back(&store, &install, &shared), None, "another build over it");
	}

	#[test]
	fn a_skipped_build_is_passed_over_until_a_newer_one_ships() {
		let store = Store { dir: std::env::temp_dir().join("tern-update-unused") };
		let skipped = release("b", "bbbbbbbbbb");
		let shared = Shared { skipped: Some(skipped.clone()), ..Shared::default() };
		assert!(!takes(&store, &shared, &skipped));
		assert!(takes(&store, &shared, &release("c", "cccccccccc")));
		assert!(takes(&store, &Shared::default(), &skipped));
	}

	#[cfg(unix)]
	#[test]
	fn a_download_that_fails_its_checksum_is_never_ready() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let (base, _) = serve(&name, bytes, &"0".repeat(64));
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		let status = check(&base, &Access::fixed("good"), &install, &store, &mut drop);
		assert!(matches!(&status, Status::Failed(why) if why.contains("checksum")), "{status:?}");
		assert_eq!(store.load().ready, None);
		assert_eq!(install_ready(&install, &store).expect("install"), None);
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "old");
	}

	#[cfg(unix)]
	#[test]
	fn install_newest_swaps_the_new_build_in_at_once() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let (base, _) = serve(&name, bytes, &sha);
		let installed =
			install_newest(&base, &install, &mut |_, _| {}, &mut |_, _| {}).expect("install");
		assert_eq!(installed, Some(release("20260930-120000-abcdef0", "abcdef0123456789")));
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
		// Nothing staged stays beside it; elsewhere than macOS the old build
		// waits aside for the next sweep.
		let staged = fs::read_dir(&install.dir)
			.expect("dir")
			.flatten()
			.any(|e| e.file_name().to_string_lossy().starts_with(".tern-update-"));
		assert!(!staged);
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn a_remote_update_keeps_a_running_bundle_until_its_last_program_exits() {
		use std::io::Read as _;

		const NAME: &str =
			"update::tests::a_remote_update_keeps_a_running_bundle_until_its_last_program_exits";
		/// Set on the copy of the test binary run as the bundle's helper:
		/// there the test only waits for its input to end (macOS can kill a
		/// copy of a system program such as `/bin/cat`, even signed again).
		const HELPER_ENV: &str = "TERN_TEST_BUNDLE_HELPER";
		if std::env::var_os(HELPER_ENV).is_some() {
			io::copy(&mut io::stdin(), &mut io::sink()).expect("wait for EOF");
			return;
		}
		let tmp = tempfile::tempdir().expect("tmp");
		let root = tmp.path().canonicalize().expect("absolute process paths");
		let (name, bytes, install) = package(&root, "new");
		let helper = install.exe.with_file_name("helper");
		fs::copy(std::env::current_exe().expect("exe"), &helper).expect("install a helper");
		let mut child = Command::new(&helper)
			.args(["--exact", NAME])
			.env(HELPER_ENV, "1")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.spawn()
			.expect("start the helper");
		// The test harness prints before it runs a test: a helper killed at
		// launch ends the pipe instead.
		child
			.stdout
			.as_mut()
			.expect("piped")
			.read_exact(&mut [0])
			.expect("the helper runs");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let (base, _) = serve(&name, bytes, &sha);
		install_newest(&base, &install, &mut |_, _| {}, &mut |_, _| {}).expect("install");
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
		install.sweep();
		assert_eq!(child.try_wait().expect("helper status"), None, "the helper still runs");
		let running = stencil_os::process::executables()
			.into_iter()
			.find(|path| path.starts_with(&install.dir) && path.ends_with("Contents/MacOS/helper"))
			.expect("macOS can still locate the running helper");
		assert_eq!(fs::read_to_string(running.with_file_name("tern")).expect("old exe"), "old");
		assert!(child.wait().expect("helper exits on EOF").success());
		install.sweep();
		assert_eq!(names(&install.dir), ["Tern.app"]);
	}

	#[test]
	fn offers_keep_only_tree_patches_they_can_use() {
		let body = |patch: &str| {
			format!(
				r#"{{"build":{{"id":"b","version":"0.1.0","commit":"abcdef0123","created_at":"2026-09-30T12:00:00Z"}},"file":{{"name":"a.zip","size":3,"sha256":"{}"}},"download":"https://r2/x"{patch}}}"#,
				"a".repeat(64)
			)
		};
		let patch = |format: &str, size: &str, sha: &str| {
			format!(
				r#","patch":{{"format":"{format}","from":"f","from_sha256":"{}","size":{size},"sha256":"{sha}","url":"https://r2/p"}}"#,
				"b".repeat(64)
			)
		};
		let offer =
			parse_offer(body(&patch("tree", "7", &"C".repeat(64))).as_bytes()).expect("offer");
		assert_eq!(
			offer.patch,
			Some(Patch {
				from:   String::from("f"),
				size:   7,
				sha256: "c".repeat(64),
				url:    String::from("https://r2/p"),
			})
		);
		assert_eq!(offer.download_size(), 7);
		// Patches Tern can't use leave the build as it is: downloaded whole.
		for unusable in [
			patch("file", "7", &"c".repeat(64)),
			patch("tree", "\"7\"", &"c".repeat(64)),
			patch("tree", "7", "abc"),
			String::from(r#","patch":null"#),
		] {
			let offer = parse_offer(body(&unusable).as_bytes()).expect("offer");
			assert_eq!(offer.patch, None, "{unusable}");
			assert_eq!(offer.download_size(), 3);
		}
	}

	#[test]
	fn a_renamed_bundle_is_patched_from_where_it_is() {
		use serde_json::json;
		use tree::tests::{A, A_B, B, container, file};

		let tmp = tempfile::tempdir().expect("tmp");
		let dir = tmp.path().join("Applications");
		let bundle = dir.join("My Tern.app");
		fs::create_dir_all(bundle.join("Contents/MacOS")).expect("mkdir");
		fs::write(bundle.join("Contents/MacOS/tern"), A).expect("write");
		fs::write(bundle.join("Contents/Info.plist"), "plist").expect("write");
		let install = Install {
			dir,
			exe: bundle.join("Contents/MacOS/tern"),
			bundle: Some(String::from("My Tern.app")),
		};
		let entries = json!([
			{ "path": "Tern.app", "type": "dir", "mode": 0o755 },
			{ "path": "Tern.app/Contents", "type": "dir", "mode": 0o755 },
			file("Tern.app/Contents/Info.plist", b"plist", Some(("Tern.app/Contents/Info.plist", b"plist")), None),
			{ "path": "Tern.app/Contents/MacOS", "type": "dir", "mode": 0o755 },
			file("Tern.app/Contents/MacOS/tern", B, Some(("Tern.app/Contents/MacOS/tern", A)), Some((0, A_B.len()))),
		]);
		let patch = tmp.path().join("patch");
		fs::write(&patch, container(&entries, &[A_B])).expect("write");
		let root = tmp.path().join("root");
		fs::create_dir(&root).expect("mkdir");
		tree::reconstruct(
			&patch,
			&tree::tests::digest_at(&patch),
			&|p| install.source(p),
			&|_| true,
			&root,
			&mut |_, _| {},
		)
		.expect("reconstruct");
		let pairs = install.entries(&root).expect("entries");
		assert_eq!(pairs, [(root.join("Tern.app"), bundle.clone())]);
		swap(&pairs, 9).expect("swap");
		assert_eq!(fs::read(bundle.join("Contents/MacOS/tern")).expect("exe"), B);
		assert_eq!(fs::read(bundle.join("Contents/Info.plist")).expect("plist"), b"plist");
	}

	#[test]
	fn other_packages_are_patched_from_the_executables_folder() {
		let install = Install {
			dir:    PathBuf::from("/opt/tern"),
			exe:    PathBuf::from("/opt/tern/tern-renamed"),
			bundle: None,
		};
		assert_eq!(
			install.source(&format!("tern/{PACKAGED_EXE}")),
			Some(PathBuf::from("/opt/tern/tern-renamed"))
		);
		assert_eq!(install.source("tern/conpty.dll"), Some(PathBuf::from("/opt/tern/conpty.dll")));
		assert_eq!(install.source("tern"), None);
		assert_eq!(install.source("other/tern"), None);
	}

	/// The tree patch from this platform's [`package`] installation (its
	/// executable holding `installed`) to the package of "new".
	#[cfg(unix)]
	fn package_patch(installed: &[u8], extra: Option<serde_json::Value>) -> Vec<u8> {
		use serde_json::json;
		use tree::tests::{container, file};
		/// "old" → "new" by `hdiffz -m-6 -SD -c-zstd-21-24` (v5.1.3).
		const OLD_NEW: &[u8] = include_bytes!("../tests/fixtures/update/old-new.hdiff");
		let mut entries = if cfg!(target_os = "macos") {
			json!([
				{ "path": "tern.app", "type": "dir", "mode": 0o755 },
				{ "path": "tern.app/Contents", "type": "dir", "mode": 0o755 },
				{ "path": "tern.app/Contents/MacOS", "type": "dir", "mode": 0o755 },
			])
		} else {
			json!([{ "path": "tern", "type": "dir", "mode": 0o755 }])
		};
		let exe = if cfg!(target_os = "macos") {
			"tern.app/Contents/MacOS/tern"
		} else {
			"tern/tern"
		};
		let list = entries.as_array_mut().expect("array");
		list.push(file(exe, b"new", Some((exe, installed)), Some((0, OLD_NEW.len()))));
		list.extend(extra);
		container(&entries, &[OLD_NEW])
	}

	#[cfg(unix)]
	#[test]
	/// On any platform: the signed tree vouches for the patch's result.
	fn a_tree_patch_updates_from_the_installed_files() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let patch = package_patch(b"old", None);
		let patch_size = patch.len() as u64;
		let patch_sha = hex::encode(&Sha256::digest(&patch));
		let index = serve_index(&name, bytes, &sha, Some((patch, patch_sha)));
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");

		let mut seen = Vec::new();
		let status =
			check(&index.base, &Access::fixed("good"), &install, &store, &mut |s| seen.push(s));
		let release = release("20260930-120000-abcdef0", "abcdef0123456789");
		assert_eq!(status, Status::Ready(release.clone()));
		assert_eq!(index.patches.load(Ordering::SeqCst), 1);
		assert_eq!(index.downloads.load(Ordering::SeqCst), 0, "the archive stays where it is");
		assert!(seen.iter().any(|s| matches!(
			s,
			Status::Downloading { received, total, .. } if *received == patch_size && *total == patch_size
		)));
		// Once downloaded, the rebuild reports its own progress, to the end.
		let downloaded = seen
			.iter()
			.rposition(|s| matches!(s, Status::Downloading { .. }))
			.expect("downloading");
		assert!(seen[downloaded..].iter().any(|s| matches!(
			s,
			Status::Preparing { done, total, .. } if *total == 3 && *done == 3
		)));
		assert!(!store.build_dir(&release.id).join(PATCH_FILE).exists());
		assert_eq!(install_ready(&install, &store).expect("install"), Some(release));
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
	}

	#[cfg(unix)]
	#[test]
	fn a_pending_patch_is_waited_for_then_downloaded_alone() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let patch = package_patch(b"old", None);
		let patch_sha = hex::encode(&Sha256::digest(&patch));
		let index = serve_index(&name, bytes, &sha, Some((patch, patch_sha)));
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		let access = Access::fixed("good");

		// Pending: nothing downloaded, and the next check is due soon though
		// this one just answered.
		index.pending.store(true, Ordering::SeqCst);
		let status = check(&index.base, &access, &install, &store, &mut drop);
		assert_eq!(status, Status::Waiting);
		assert_eq!(index.downloads.load(Ordering::SeqCst), 0);
		assert_eq!(index.patches.load(Ordering::SeqCst), 0);
		let shared = store.load();
		let since = shared.waiting.as_ref().expect("waiting").since;
		assert!(shared.due(shared.checked), "a pending patch is checked for again");
		assert_eq!(shared.retry(now()), PATCH_RETRY);
		// Asked again while pending: the wait keeps its start.
		check(&index.base, &access, &install, &store, &mut drop);
		assert_eq!(store.load().waiting.map(|w| w.since), Some(since));
		assert_eq!(index.downloads.load(Ordering::SeqCst), 0);

		// The patch is stored by the next check: only it is downloaded.
		index.pending.store(false, Ordering::SeqCst);
		let status = check(&index.base, &access, &install, &store, &mut drop);
		let release = release("20260930-120000-abcdef0", "abcdef0123456789");
		assert_eq!(status, Status::Ready(release));
		assert_eq!(index.patches.load(Ordering::SeqCst), 1);
		assert_eq!(index.downloads.load(Ordering::SeqCst), 0);
		let shared = store.load();
		assert_eq!(shared.waiting, None);
		assert!(!shared.due(shared.checked));
		assert_eq!(shared.retry(now()), RETRY);
	}

	#[cfg(unix)]
	#[test]
	fn a_patch_pending_too_long_gives_way_to_the_archive() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let index = serve_index(&name, bytes, &sha, None);
		index.pending.store(true, Ordering::SeqCst);
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		// Pending for another build since long ago: this build's wait starts.
		let long_ago = now() - PATCH_WAIT.as_secs() - 1;
		let old = PatchWait { build: String::from("20260901-000000-0000000"), since: long_ago };
		store
			.save(&Shared { waiting: Some(old), ..Shared::default() })
			.expect("save");
		check(&index.base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(index.downloads.load(Ordering::SeqCst), 0);
		// This build's patch pending past the bound: the archive comes.
		let mut shared = store.load();
		shared.waiting.as_mut().expect("waiting").since = long_ago;
		store.save(&shared).expect("save");
		let status = check(&index.base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(status, Status::Ready(release("20260930-120000-abcdef0", "abcdef0123456789")));
		assert_eq!(index.downloads.load(Ordering::SeqCst), 1);
		assert_eq!(store.load().waiting, None);
	}

	/// A build whose signed manifest lists no tree for the target (built
	/// before tree digests) gets no patch used or waited for: the whole
	/// archive the manifest lists.
	#[cfg(unix)]
	#[test]
	fn without_a_signed_tree_patches_are_never_used() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let patch = package_patch(b"old", None);
		let patch_sha = hex::encode(&Sha256::digest(&patch));
		let index = serve_index(&name, bytes.clone(), &sha, Some((patch, patch_sha)));
		let untreed = crate::signed::tests::manifest("tern", "0.1.0", "stable", &[(
			&name,
			target(),
			bytes.len() as u64,
			&sha,
		)]);
		index.sign(untreed);
		index.pending.store(true, Ordering::SeqCst);
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		let release = release("20260930-120000-abcdef0", "abcdef0123456789");
		let status = check(&index.base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(status, Status::Ready(release), "a pending patch isn't waited for");
		assert_eq!(store.load().waiting, None);
		index.pending.store(false, Ordering::SeqCst);
		fs::write(&install.exe, "old").expect("reset");
		install_newest(&index.base, &install, &mut |_, _| {}, &mut |_, _| {}).expect("install");
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
		assert_eq!(index.patches.load(Ordering::SeqCst), 0, "a patch at hand isn't taken");
		assert_eq!(index.downloads.load(Ordering::SeqCst), 2);
	}

	/// A patch whose entries aren't the signed tree (here a tree with one
	/// more file than the patch makes) is refused before anything is built,
	/// and the whole archive comes instead.
	#[cfg(unix)]
	#[test]
	fn a_patch_that_doesnt_make_the_signed_tree_gives_way_to_the_archive() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let patch = package_patch(b"old", None);
		let patch_sha = hex::encode(&Sha256::digest(&patch));
		let index = serve_index(&name, bytes.clone(), &sha, Some((patch, patch_sha)));
		let folder = if cfg!(target_os = "macos") {
			"tern.app/Contents/MacOS"
		} else {
			"tern"
		};
		let extra = tree::tests::file(&format!("{folder}/extra"), b"x", None, Some((0, 1)));
		let other = tree::tests::digest_of(&package_patch(b"old", Some(extra)));
		let mut manifest = crate::signed::tests::manifest("tern", "0.1.0", "stable", &[(
			&name,
			target(),
			bytes.len() as u64,
			&sha,
		)]);
		manifest.extend_from_slice(format!("tree {other} {}\n", target()).as_bytes());
		index.sign(manifest);
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		let status = check(&index.base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(status, Status::Ready(release("20260930-120000-abcdef0", "abcdef0123456789")));
		assert_eq!(index.patches.load(Ordering::SeqCst), 1);
		assert_eq!(index.downloads.load(Ordering::SeqCst), 1);
		install_ready(&install, &store).expect("install");
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
	}

	/// A build without a signed manifest, or whose manifest was changed
	/// after signing (the archive swapped for another), is never
	/// downloaded, here or for another machine; only a version asked for by
	/// name from before the signing floor is taken without one.
	#[cfg(unix)]
	#[test]
	fn a_build_not_signed_by_stencil_is_never_downloaded() {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let forged = hex::encode(&Sha256::digest(b"forged"));
		let index = serve_index(&name, bytes.clone(), &sha, None);
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");
		let access = Access::fixed("good");
		let refused = |index: &Index| {
			let status = check(&index.base, &access, &install, &store, &mut drop);
			assert!(matches!(status, Status::Failed(_)), "{status:?}");
			assert_eq!(store.load().ready, None);
			assert!(install_newest(&index.base, &install, &mut |_, _| {}, &mut |_, _| {}).is_err());
			assert!(latest(&index.base, target(), None).is_err());
			assert_eq!(index.downloads.load(Ordering::SeqCst), 0);
			assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "old");
		};
		index.signed.store(false, Ordering::SeqCst);
		refused(&index);
		assert!(!signed::required("0.1.0", signed::TERN_FLOOR));
		let exact = matching_at(&index.base, target(), "0.1.0").expect("from before the floor");
		assert_eq!(exact.sha256, sha);
		index.signed.store(true, Ordering::SeqCst);
		*index.manifest.lock() = crate::signed::tests::manifest("tern", "0.1.0", "stable", &[(
			&name,
			target(),
			bytes.len() as u64,
			&forged,
		)]);
		refused(&index);
		assert!(matching_at(&index.base, target(), "0.1.0").is_err());
	}

	#[test]
	fn a_patch_is_waited_for_only_while_pending_and_within_the_bound() {
		let wait = |since| PatchWait { build: String::from("b"), since };
		assert_eq!(patch_wait(None, "b", false, 100), None, "absent: no change");
		assert_eq!(patch_wait(None, "b", true, 100), Some(wait(100)));
		assert_eq!(patch_wait(Some(&wait(40)), "b", true, 100), Some(wait(40)));
		let bound = PATCH_WAIT.as_secs();
		assert_eq!(patch_wait(Some(&wait(0)), "b", true, bound), None);
		assert_eq!(patch_wait(Some(&wait(0)), "b", true, bound - 1), Some(wait(0)));
		let other = PatchWait { build: String::from("a"), since: 0 };
		assert_eq!(patch_wait(Some(&other), "b", true, bound), Some(wait(bound)));
		assert_eq!(patch_wait(Some(&wait(0)), "b", false, 1), None, "the patch came");
		assert_eq!(patch_wait(Some(&wait(500)), "b", true, 100), Some(wait(100)), "clock went back");
	}

	/// Checks a broken patch from `serve_index`'s answer leaves the update to
	/// the archive: `patch`, and the SHA-256 the answer claims for it (its
	/// own when `None`).
	#[cfg(unix)]
	fn falls_back(patch: Vec<u8>, claimed: Option<String>) {
		use std::sync::atomic::Ordering;
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, install) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let claimed = claimed.unwrap_or_else(|| hex::encode(&Sha256::digest(&patch)));
		let index = serve_index(&name, bytes, &sha, Some((patch, claimed)));
		let store = Store { dir: tmp.path().join("updates") };
		fs::create_dir_all(&store.dir).expect("mkdir");

		let status = check(&index.base, &Access::fixed("good"), &install, &store, &mut drop);
		assert_eq!(status, Status::Ready(release("20260930-120000-abcdef0", "abcdef0123456789")));
		assert_eq!(index.patches.load(Ordering::SeqCst), 1);
		assert_eq!(index.downloads.load(Ordering::SeqCst), 1);
		install_ready(&install, &store).expect("install");
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
		// The remote update takes the same way (`tern remote update`).
		fs::write(&install.exe, "old").expect("reset");
		let installed = install_newest(&index.base, &install, &mut |_, _| {}, &mut |_, _| {});
		assert!(installed.expect("install").is_some());
		assert_eq!(index.downloads.load(Ordering::SeqCst), 2);
		assert_eq!(fs::read_to_string(&install.exe).expect("exe"), "new");
	}

	#[cfg(unix)]
	#[test]
	fn a_patch_that_fails_its_checksum_falls_back_to_the_archive() {
		falls_back(package_patch(b"old", None), Some("0".repeat(64)));
	}

	#[cfg(unix)]
	#[test]
	fn a_patch_from_other_installed_files_falls_back_to_the_archive() {
		falls_back(package_patch(b"another build", None), None);
	}

	#[cfg(unix)]
	#[test]
	fn a_patch_with_an_unsafe_path_falls_back_to_the_archive() {
		let escape = tree::tests::file("../escape", b"x", Some(("tern/tern", b"old")), None);
		falls_back(package_patch(b"old", Some(escape)), None);
	}

	#[cfg(unix)]
	#[test]
	fn a_check_names_the_installed_commit() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, _) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let index = serve_index(&name, bytes, &sha, None);
		latest(&index.base, target(), Some("abcdef0123")).expect("latest");
		latest(&index.base, target(), Some("abc&x=1")).expect("latest");
		latest(&index.base, target(), None).expect("latest");
		assert_eq!(*index.queries.lock(), ["from_commit=abcdef0123", "", ""]);
	}

	#[cfg(unix)]
	#[test]
	fn a_machine_gets_this_version_when_it_is_published_else_the_newest() {
		let tmp = tempfile::tempdir().expect("tmp");
		let (name, bytes, _) = package(tmp.path(), "new");
		let sha = hex::encode(&Sha256::digest(&bytes));
		let index = serve_index(&name, bytes, &sha, None);
		let target = target();
		let offer = matching_at(&index.base, target, "0.1.0").expect("this version");
		assert_eq!(offer.release.version, "0.1.0");
		assert_eq!(*index.asked.lock(), [format!("/api/products/tern/versions/0.1.0/{target}")]);
		index.asked.lock().clear();
		let offer = matching_at(&index.base, target, "0.0.9").expect("the newest");
		assert_eq!(offer.release.version, "0.1.0");
		assert_eq!(*index.asked.lock(), [
			format!("/api/products/tern/versions/0.0.9/{target}"),
			format!("/api/products/tern/latest/{target}"),
		]);
		index.asked.lock().clear();
		// A version that can't name a path isn't asked for.
		matching_at(&index.base, target, "../0.1.0").expect("the newest");
		assert_eq!(*index.asked.lock(), [format!("/api/products/tern/latest/{target}")]);
	}

	/// A bundle rebuilt by copying an ad-hoc signed one keeps a valid
	/// signature: the files' bytes and modes are all `codesign` checks.
	#[cfg(target_os = "macos")]
	#[test]
	fn copies_keep_a_bundles_signature() {
		use serde_json::{Value, json};
		use tree::tests::{container, sha};

		fn walk(root: &Path, rel: &str, entries: &mut Vec<Value>) {
			use std::os::unix::fs::PermissionsExt as _;
			let mut children: Vec<_> = fs::read_dir(root.join(rel))
				.expect("dir")
				.map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
				.collect();
			children.sort();
			for name in children {
				let path = format!("{rel}/{name}");
				let meta = fs::symlink_metadata(root.join(&path)).expect("meta");
				if meta.is_dir() {
					entries.push(json!({ "path": path, "type": "dir", "mode": 0o755 }));
					walk(root, &path, entries);
				} else {
					let bytes = fs::read(root.join(&path)).expect("read");
					entries.push(json!({
						"path": path, "type": "file", "mode": meta.permissions().mode() & 0o777,
						"size": bytes.len(), "sha256": sha(&bytes),
						"from": { "path": path, "sha256": sha(&bytes) },
					}));
				}
			}
		}

		let tmp = tempfile::tempdir().expect("tmp");
		let old = tmp.path().join("old");
		let bundle = old.join("Tern.app");
		fs::create_dir_all(bundle.join("Contents/MacOS")).expect("mkdir");
		fs::copy("/usr/bin/true", bundle.join("Contents/MacOS/tern")).expect("copy");
		fs::write(
			bundle.join("Contents/Info.plist"),
			r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>tern</string>
<key>CFBundleIdentifier</key><string>so.stencil.tern.test</string>
</dict></plist>"#,
		)
		.expect("plist");
		let codesign = |args: &[&str], path: &Path| {
			Command::new("/usr/bin/codesign")
				.args(args)
				.arg(path)
				.output()
				.expect("codesign")
		};
		let signed = codesign(&["--force", "--sign", "-"], &bundle);
		assert!(signed.status.success(), "{}", String::from_utf8_lossy(&signed.stderr));

		let mut entries = vec![json!({ "path": "Tern.app", "type": "dir", "mode": 0o755 })];
		walk(&old, "Tern.app", &mut entries);
		let patch = tmp.path().join("patch");
		fs::write(&patch, container(&Value::Array(entries), &[])).expect("write");
		let root = tmp.path().join("root");
		fs::create_dir(&root).expect("mkdir");
		tree::reconstruct(
			&patch,
			&tree::tests::digest_at(&patch),
			&|p| Some(old.join(p)),
			&|_| true,
			&root,
			&mut |_, _| {},
		)
		.expect("reconstruct");
		let verified = codesign(&["--verify", "--strict"], &root.join("Tern.app"));
		assert!(verified.status.success(), "{}", String::from_utf8_lossy(&verified.stderr));
	}

	#[test]
	fn replaced_names_only_what_installs_set_aside() {
		assert!(replaced(Path::new("/opt/tern/.tern.old-1759450000")));
		assert!(replaced(Path::new("/opt/tern/.tern.old-1759450000 (deleted)")));
		assert!(replaced(Path::new("/Applications/.Tern.app.old-17/Contents/MacOS/tern")));
		assert!(!replaced(Path::new("/opt/tern/tern")));
		assert!(!replaced(Path::new("/home/me/.local/tern/tern")));
	}

	#[test]
	fn only_a_disk_image_or_translocated_bundle_is_told_to_move() {
		let denied = io::Error::from(io::ErrorKind::PermissionDenied);
		let read_only = io::Error::from(io::ErrorKind::ReadOnlyFilesystem);
		let moves = |message: &str| message.contains("Move Tern to the Applications folder");
		let applications = unwritable(Path::new("/Applications"), true, &denied);
		assert!(!moves(&applications), "{applications}");
		assert!(applications.contains("/Applications") && applications.contains("administrator"));
		assert!(moves(&unwritable(Path::new("/Volumes/Tern"), true, &read_only)));
		let work = unwritable(Path::new("/Volumes/Work/Applications"), true, &denied);
		assert!(!moves(&work), "{work}");
		assert!(work.starts_with("Tern can't update itself in /Volumes/Work/Applications"));
		assert!(work.contains("administrator"), "{work}");
		let translocated = Path::new("/private/var/folders/x/T/AppTranslocation/0A1B/d");
		let translocated = unwritable(translocated, true, &read_only);
		assert!(translocated.contains("quarantine"), "{translocated}");
		let opt = unwritable(Path::new("/opt/tern"), false, &read_only);
		assert!(opt.starts_with("Tern can't update itself in /opt/tern"), "{opt}");
		assert!(!opt.contains("administrator"), "{opt}");
	}

	#[test]
	fn a_copy_a_package_manager_installed_is_left_alone() {
		let tmp = tempfile::tempdir().expect("tmp");
		let root = dunce::canonicalize(tmp.path()).expect("canonical");
		let installed = |dir: &str| {
			let exe = root.join(dir).join(if cfg!(target_os = "macos") {
				"Tern.app/Contents/MacOS/tern"
			} else {
				"tern"
			});
			fs::create_dir_all(exe.parent().expect("folder")).expect("folder");
			fs::write(&exe, "tern").expect("exe");
			exe
		};
		let mise = installed(".local/share/mise/installs/github-stencil-hq-tern/1.0.2/tern");
		let why = Install::locate(&mise).expect_err("mise's copy");
		assert!(why.contains("mise"), "{why}");
		let brew = installed(".linuxbrew/Cellar/tern/1.0.2/bin");
		let why = Install::locate(&brew).expect_err("Homebrew's copy");
		assert!(why.contains("Homebrew"), "{why}");
		// Started through a link from elsewhere.
		#[cfg(unix)]
		{
			let link = root.join("tern");
			std::os::unix::fs::symlink(&mise, &link).expect("link");
			let why = Install::locate(&link).expect_err("a link to mise's copy");
			assert!(why.contains("mise"), "{why}");
		}
		// The user's own copy still updates, in a folder merely named like one.
		for own in [".local/tern", "src/mise/tern"] {
			let exe = installed(own);
			assert_eq!(Install::locate(&exe).expect("own copy").exe(), exe);
		}
	}

	#[test]
	fn a_restart_is_pending_only_while_the_install_is_on_disk() {
		let tmp = tempfile::tempdir().expect("tmp");
		let exe = tmp.path().join("tern");
		fs::write(&exe, "build b").expect("write");
		let install = Install { dir: tmp.path().to_path_buf(), exe: exe.clone(), bundle: None };
		let stamp = Stamp::of(&exe).expect("stamp");
		let shared = Shared {
			installed: Some(Installed { release: release("b", "bbbbbbbbbb"), stamp }),
			..Shared::default()
		};
		assert_eq!(restart_pending(&shared, &install), Some(release("b", "bbbbbbbbbb")));
		// Something else was installed over it since.
		fs::write(&exe, "build c, longer").expect("write");
		assert_eq!(restart_pending(&shared, &install), None);
	}

	#[test]
	fn only_the_build_an_update_left_on_disk_awaits_a_restart() {
		let tmp = tempfile::tempdir().expect("tmp");
		let exe = tmp.path().join("tern");
		fs::write(&exe, "build b").expect("write");
		let install = Install { dir: tmp.path().to_path_buf(), exe: exe.clone(), bundle: None };
		let store = Store { dir: tmp.path().to_path_buf() };
		assert!(!store.awaits_restart(&install, "bbbbbbbbbb"));
		let stamp = Stamp::of(&exe).expect("stamp");
		let shared = Shared {
			installed: Some(Installed { release: release("b", "bbbbbbbbbb"), stamp }),
			..Shared::default()
		};
		store.save(&shared).expect("save");
		assert!(store.awaits_restart(&install, "bbbbbbbbbb"));
		assert!(!store.awaits_restart(&install, "cccccccccc"));
		// Something else was installed over it since: which build is unknown.
		fs::write(&exe, "build c, longer").expect("write");
		assert!(!store.awaits_restart(&install, "bbbbbbbbbb"));
	}

	#[test]
	fn one_process_opens_the_window_of_a_restart_however_many_were_started() {
		let tmp = tempfile::tempdir().expect("tmp");
		let start = SystemTime::now();
		assert!(claim_restart(tmp.path(), "41", start).expect("first"));
		// A second Tern the same window started.
		assert!(!claim_restart(tmp.path(), "41", start).expect("duplicate"));
		// Another window restarting in the same moments keeps its own.
		assert!(claim_restart(tmp.path(), "42", start).expect("other window"));
		// A later restart under the same key (a recycled process id) is new.
		let later = start + CLAIM_FOR * 2;
		assert!(claim_restart(tmp.path(), "41", later).expect("later"));
		// The files carry the real clock; this run's is `later`.
		File::options()
			.write(true)
			.open(tmp.path().join("restart-41"))
			.and_then(|claim| claim.set_modified(later))
			.expect("age the claim");
		assert!(!claim_restart(tmp.path(), "41", later).expect("later duplicate"));
		// Old claims don't pile up.
		assert!(claim_restart(tmp.path(), "43", start + CLAIM_FOR * 20).expect("much later"));
		assert!(!tmp.path().join("restart-42").exists());
	}
}
