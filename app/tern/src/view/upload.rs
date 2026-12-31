//! Files from this machine attached on another host ([`start`]).
//!
//! A pane or Carly on a remote host can't read this machine's files by
//! their paths: each file is copied to the host first, into
//! [`wire::ATTACHMENTS`] named by its content ([`cache_dir`]: one already
//! there is reused, as the daemon's pasted images are), on a worker thread
//! while an info toast shows the bytes sent. Then the copies' paths there
//! go where the files were dropped or pasted: typed or attached in the
//! pane ([`super::files::drag::paths_text`]), or as Carly's file
//! attachments. A file a picker handed over whole, with no path here
//! (Android's documents), goes the same way ([`start_blobs`]). Pictures made
//! here for an agent on any host, this one too, are put there without a
//! word ([`pictures`]). A host
//! whose Tern predates [`wire::PUT`] takes none ([`client`]). Files moved
//! into a folder the user picks on the host, or from it to this machine,
//! are [`super::transfer`]'s.

use std::{
	fs,
	io::{self, Read as _},
	path::{Path, PathBuf},
	sync::Arc,
	time::{Duration, Instant},
};

use flume::{Receiver, Sender};
use stencil_hash::{StableHasher, stable_hash};
use stencil_i18n::tr;
use stencil_kit::ToastLevel;
use stencil_ui::{Blob, NodeId};

use super::Tern;
use crate::{
	browse::Entry,
	daemon::{
		client::{Client, Depth},
		wire,
	},
	session::hosts::{self, HostId},
};

/// How long the host may take to list an attachment's folder.
const LIST_WAIT: Duration = Duration::from_secs(10);

/// Where the copies' paths go once the files are on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
	/// Terminal pane `pane`, as dropped files are handed to it; `paste`:
	/// through the paste settings, as a paste.
	Pane {
		/// The pane.
		pane:  u64,
		/// It came as a paste.
		paste: bool,
	},
	/// Carly's field `0`, as file attachments.
	Carly(NodeId),
}

/// A file to copy to a host.
enum Local {
	/// One on this machine.
	Path(PathBuf),
	/// One a picker handed over whole.
	Blob(Blob),
}

impl Local {
	/// Its name, as its copy is called.
	fn name(&self) -> String {
		match self {
			Self::Path(path) => name_of(path),
			Self::Blob(blob) => Some(name_of(Path::new(&blob.name)))
				.filter(|name| !name.is_empty())
				.unwrap_or_else(|| tr!("stage.upload.document").into_owned()),
		}
	}
}

/// A picture for [`pictures`].
pub(super) struct Picture {
	/// What its asker knows it by.
	pub key:  usize,
	/// Its file name on another host.
	pub name: String,
	/// Its PNG file.
	pub png:  Vec<u8>,
}

/// Where [`pictures`] put each picture, by its key, or why not.
pub(super) type Placed = Result<Vec<(usize, PathBuf)>, String>;

/// What [`pictures`]' asker does with them.
type Then = Box<dyn FnOnce(&mut Tern, Placed)>;

/// What the workers report (on [`Tern::uploads`]).
pub struct Uploads {
	/// Who waits for the pictures asked for ([`pictures`]), by ticket.
	waiting: Vec<(u64, Then)>,
	/// The last ticket given out.
	ticket:  u64,
	/// The workers' side.
	tx:      Sender<News>,
	/// The window's side.
	rx:      Receiver<News>,
}

impl Default for Uploads {
	fn default() -> Self {
		let (tx, rx) = flume::unbounded();
		Self { waiting: Vec::new(), ticket: 0, tx, rx }
	}
}

/// A worker's report.
enum News {
	/// `sent` of `total` bytes are on the host.
	Sent {
		/// What goes where ("notes.pdf to box").
		label: String,
		/// Bytes sent so far.
		sent:  u64,
		/// Bytes of every file.
		total: u64,
	},
	/// Every file is there, at `paths`.
	Done {
		/// What went where.
		label:  String,
		/// Where the paths go.
		target: Target,
		/// The copies' absolute paths on the host.
		paths:  Vec<PathBuf>,
	},
	/// The pictures asked for under `ticket` are done.
	Pictures {
		/// Who asked.
		ticket: u64,
		/// Where they are.
		placed: Placed,
	},
	/// A file did not get there.
	Failed {
		/// The host's name.
		host:  String,
		/// The file's name.
		name:  String,
		/// Why.
		error: String,
	},
}

/// A file that did not get to the host, and why.
struct Failure {
	/// Its name.
	name:  String,
	/// Why.
	error: String,
}

impl Failure {
	/// `error` about the file named `name`.
	fn new(name: &str, error: impl ToString) -> Self {
		Self { name: name.to_owned(), error: error.to_string() }
	}
}

/// Remote host `host`'s daemon when it takes files from this window; else
/// why not, as a drop's hint or a toast says it (`verb`: what the user
/// can't do, "attach" files from this machine).
pub fn client(app: &Tern, host: HostId, verb: &str) -> Result<Client, String> {
	let Some(client) = app.session.files_client(host) else {
		return Err(tr!(
			"stage.upload.isn_t_connected",
			host_name_app_host = stencil_i18n::Arg::display(&(host_name(app, host))),
		));
	};
	if !client.takes_put() {
		let to = tr!(
			"stage.upload.files_from",
			verb = AsRef::<str>::as_ref(&verb),
			hosts_this_machine = hosts::this_machine().as_ref(),
		);
		let old = super::hosts::too_old(&host_name(app, host), &to);
		return Err(format!("{}. {}", old.title, old.detail));
	}
	Ok(client)
}

/// How toasts name host `host`.
pub(super) fn host_name(app: &Tern, host: HostId) -> String {
	app.session
		.host(host)
		.map_or_else(|| tr!("stage.upload.the_other_host").into_owned(), |h| h.name.clone())
}

/// Copies `files` (on this machine) to remote host `host` on a worker
/// thread, then hands the copies' paths to `target`; a host that can't
/// take them says why in an error toast.
pub fn start(app: &mut Tern, host: HostId, files: Vec<PathBuf>, target: Target) {
	begin(app, host, files.into_iter().map(Local::Path).collect(), target);
}

/// [`start`] for files a picker handed over whole (`blobs`: their names
/// and bytes), which have no path on this machine.
pub fn start_blobs(app: &mut Tern, host: HostId, blobs: Vec<Blob>, target: Target) {
	begin(app, host, blobs.into_iter().map(Local::Blob).collect(), target);
}

/// Has `make` draw pictures on a worker thread, puts them on host `host` and
/// hands `then` their paths there; with an error none is.
pub(super) fn pictures(
	app: &mut Tern,
	host: HostId,
	make: impl FnOnce() -> Vec<Picture> + Send + 'static,
	then: impl FnOnce(&mut Tern, Placed) + 'static,
) {
	let client = if hosts::on_this_machine(host) {
		None
	} else {
		match client(app, host, "attach") {
			Ok(client) => Some(client),
			Err(why) => return then(app, Err(why)),
		}
	};
	let ticket = app.uploads.ticket + 1;
	app.uploads.ticket = ticket;
	app.uploads.waiting.push((ticket, Box::new(then)));
	let tx = app.uploads.tx.clone();
	let wake = app.service_wake(super::services::Capability::Upload);
	let spawned =
		stencil_thread::Builder::new("tern-pictures", stencil_thread::Qos::User).spawn(move || {
			// Whoever waits must hear back even when a malformed document
			// panics the drawing.
			let placed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(make))
				.map_err(|_| String::from("the pictures could not be drawn"))
				.and_then(|pictures| put(client.as_ref(), pictures));
			let _ = tx.send(News::Pictures { ticket, placed });
			wake.wake();
		});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot start the picture worker");
		settle(app, ticket, Err(error.to_string()));
	}
}

/// Puts `pictures` on `client`'s host, or this machine without one, where an
/// agent reads them by path.
fn put(client: Option<&Client>, pictures: Vec<Picture>) -> Placed {
	let Some(client) = client else {
		return pictures
			.into_iter()
			.map(|p| Ok((p.key, crate::daemon::save_image(&p.png).map_err(|e| e.to_string())?)))
			.collect();
	};
	let (keys, files): (Vec<_>, Vec<_>) = pictures
		.into_iter()
		.map(|Picture { key, name, png }| {
			let mime = String::from("image/png");
			(key, Local::Blob(Blob { name, mime, bytes: Arc::from(png) }))
		})
		.unzip();
	let paths = send(client, &files, &mut |_, _| {})
		.map_err(|Failure { name, error }| format!("{name}: {error}"))?;
	Ok(keys.into_iter().zip(paths).collect())
}

/// Hands who waits under `ticket` what became of their pictures.
fn settle(app: &mut Tern, ticket: u64, placed: Placed) {
	if let Some(at) = app.uploads.waiting.iter().position(|(t, _)| *t == ticket) {
		let (_, then) = app.uploads.waiting.remove(at);
		then(app, placed);
	}
}

/// Copies `files` to remote host `host` ([`start`], [`start_blobs`]).
fn begin(app: &mut Tern, host: HostId, files: Vec<Local>, target: Target) {
	if files.is_empty() {
		return;
	}
	let client = match client(app, host, "attach") {
		Ok(client) => client,
		Err(why) => {
			let what = tr!(
				"stage.upload.couldn_t_attach_files_on",
				host_name_app_host = stencil_i18n::Arg::display(&(host_name(app, host))),
			);
			stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &what, &why);
			return;
		},
	};
	let host = host_name(app, host);
	let label = match files.as_slice() {
		[one] => tr!(
			"stage.upload.to",
			one_name = stencil_i18n::Arg::display(&(one.name())),
			host = AsRef::<str>::as_ref(&host),
		),
		many => tr!(
			"stage.upload.many_len_plural_one_other_files_to",
			many_len = many.len(),
			host = AsRef::<str>::as_ref(&host),
		),
	};
	let tx = app.uploads.tx.clone();
	let wake = app.service_wake(super::services::Capability::Upload);
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Info,
		&tr!("stage.upload.uploading", label = AsRef::<str>::as_ref(&label),),
		"",
	);
	let spawned =
		stencil_thread::Builder::new("tern-upload", stencil_thread::Qos::User).spawn(move || {
			let tell = |news: News| {
				let _ = tx.send(news);
				wake.wake();
			};
			let mut last = Instant::now();
			let sent = send(&client, &files, &mut |sent, total| {
				// A toast per chunk at most every 100 ms, and the last one.
				if sent == total || last.elapsed() >= Duration::from_millis(100) {
					last = Instant::now();
					tell(News::Sent { label: label.clone(), sent, total });
				}
			});
			tell(match sent {
				Ok(paths) => News::Done { label, target, paths },
				Err(Failure { name, error }) => News::Failed { host, name, error },
			});
		});
	if let Err(error) = spawned {
		tracing::warn!(%error, "cannot start the upload worker");
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.upload.couldn_t_upload_the_files"),
			&error.to_string(),
		);
	}
}

/// Shows what the workers report, and hands finished uploads' paths to
/// their targets.
pub fn poll(app: &mut Tern) {
	while let Ok(news) = app.uploads.rx.try_recv() {
		match news {
			News::Sent { label, sent, total } => {
				let human = stencil_editor::file::human_size;
				let sub = tr!(
					"stage.upload.of",
					human_sent = stencil_i18n::Arg::display(&(human(sent))),
					human_total = stencil_i18n::Arg::display(&(human(total))),
				);
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Info,
					&tr!("stage.upload.uploading", label = AsRef::<str>::as_ref(&label)),
					&sub,
				);
			},
			News::Done { label, target, paths } => {
				stencil_kit::toast(
					&mut app.ui,
					&tr!("stage.upload.uploaded", label = AsRef::<str>::as_ref(&label),),
					"",
				);
				hand(app, target, &paths);
			},
			News::Pictures { ticket, placed } => settle(app, ticket, placed),
			News::Failed { host, name, error } => stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!(
					"stage.upload.couldn_t_upload_to",
					name = AsRef::<str>::as_ref(&name),
					host = AsRef::<str>::as_ref(&host),
				),
				&error,
			),
		}
	}
}

/// Hands `paths` (the copies on the host) to `target`, while it is there.
fn hand(app: &mut Tern, target: Target, paths: &[PathBuf]) {
	match target {
		Target::Pane { pane, paste } => {
			let Some(text) = super::files::drag::paths_text(app, pane, paths) else {
				return;
			};
			if paste {
				super::ask::paste(app, pane, &text, Vec::new());
			} else {
				app.paste_into(pane, &text, Vec::new());
			}
		},
		Target::Carly(input) => super::carly::attach::uploaded(app, input, paths),
	}
	app.render();
}

/// Copies `files` to [`wire::ATTACHMENTS`] on `client`'s host, each into
/// its content's folder ([`cache_dir`]; a copy already there is kept),
/// telling `progress` the bytes sent of all of them; the copies' absolute
/// paths there.
fn send(
	client: &Client,
	files: &[Local],
	progress: &mut dyn FnMut(u64, u64),
) -> Result<Vec<PathBuf>, Failure> {
	let mut sized = Vec::with_capacity(files.len());
	let mut total = 0;
	for file in files {
		let name = file.name();
		let size = match file {
			Local::Path(path) => {
				let meta = fs::metadata(path).map_err(|e| Failure::new(&name, e))?;
				if meta.is_dir() {
					return Err(Failure::new(&name, tr!("stage.upload.no_folder_attachment")));
				}
				meta.len()
			},
			Local::Blob(blob) => blob.bytes.len() as u64,
		};
		total += size;
		sized.push((file, name, size));
	}
	let mut done = 0;
	let mut out = Vec::with_capacity(sized.len());
	for (file, name, size) in sized {
		let hash = match file {
			Local::Path(path) => hash_file(path).map_err(|e| Failure::new(&name, e))?,
			Local::Blob(blob) => stable_hash(&blob.bytes),
		};
		let dir = cache_dir(hash);
		let (root, there) = listed(client, &dir).map_err(|e| Failure::new(&name, e))?;
		if !there.iter().any(|e| e.rel == name) {
			let to = format!("{dir}/{name}");
			let sent = &mut |sent| progress(done + sent, total);
			match file {
				Local::Path(path) => fs::File::open(path)
					.and_then(|mut source| client.upload(&to, None, &mut source, sent)),
				Local::Blob(blob) => {
					let mut source: &[u8] = &blob.bytes;
					client.upload(&to, None, &mut source, sent)
				},
			}
			.map_err(|e| Failure::new(&name, e))?;
		}
		done += size;
		progress(done, total);
		out.push(remote_path(&root, &name));
	}
	Ok(out)
}

/// Lists `dir` on `client`'s host and waits for the answer: its absolute
/// path there and its entries, hidden ones too (none while it doesn't
/// exist).
pub(super) fn listed(client: &Client, dir: &str) -> io::Result<(String, Vec<Entry>)> {
	let listing = client.list_dir(dir, Depth::Children { hidden: true }, false);
	let names = listing.wait(LIST_WAIT).ok_or_else(|| {
		io::Error::new(io::ErrorKind::TimedOut, tr!("stage.upload.host_timed_out").into_owned())
	})?;
	let root = listing.root().ok_or_else(|| {
		io::Error::other(
			listing
				.error()
				.unwrap_or_else(|| tr!("stage.upload.the_host_did_not_answer").into_owned()),
		)
	})?;
	Ok((root, names))
}

/// `path`'s file name, as its copy is called.
pub(super) fn name_of(path: &Path) -> String {
	path
		.file_name()
		.map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy())
		.into_owned()
}

/// The folder, `~`-relative on the host, holding the copies of files whose
/// bytes hash to `hash` (xxh3).
fn cache_dir(hash: u64) -> String {
	format!("{}/{hash:016x}", wire::ATTACHMENTS)
}

/// The xxh3 of the file at `path`'s bytes, read in pieces.
fn hash_file(path: &Path) -> io::Result<u64> {
	let mut file = fs::File::open(path)?;
	let mut hasher = StableHasher::new();
	let mut buf = vec![0; 1 << 16];
	loop {
		match file.read(&mut buf) {
			Ok(0) => return Ok(hasher.digest()),
			Ok(n) => hasher.update(&buf[..n]),
			Err(e) if e.kind() == io::ErrorKind::Interrupted => {},
			Err(e) => return Err(e),
		}
	}
}

/// `rel` (`/`-separated) in folder `root` on the host, with the separator
/// its path uses (a Windows host's may have only `\`).
pub(super) fn remote_path(root: &str, rel: &str) -> PathBuf {
	let sep = if root.contains('/') || !root.contains('\\') {
		'/'
	} else {
		'\\'
	};
	let rel = if sep == '/' {
		rel.to_owned()
	} else {
		rel.replace('/', "\\")
	};
	PathBuf::from(format!("{}{sep}{rel}", root.trim_end_matches(sep)))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_file_goes_to_the_folder_of_its_bytes_where_the_daemon_prunes() {
		let dir = tempfile::tempdir().expect("a temporary directory");
		// Past the read buffer, so the hash spans several pieces.
		let bytes: Vec<u8> = (0..50_000u32).flat_map(u32::to_le_bytes).collect();
		let (a, b, c) = (dir.path().join("a.pdf"), dir.path().join("b.pdf"), dir.path().join("c"));
		fs::write(&a, &bytes).unwrap();
		fs::write(&b, &bytes).unwrap();
		fs::write(&c, b"other").unwrap();
		let hash = |p: &Path| hash_file(p).expect("the file reads");
		assert_eq!(hash(&a), stencil_hash::stable_hash(&bytes));
		assert_eq!(cache_dir(hash(&a)), cache_dir(hash(&b)));
		assert_ne!(cache_dir(hash(&a)), cache_dir(hash(&c)));
		// The daemon prunes the folders directly in `ATTACHMENTS`.
		let target = format!("{}/{}", cache_dir(hash(&a)), name_of(&a));
		let parent = Path::new(&target).parent().and_then(Path::parent);
		assert_eq!(parent, Some(Path::new(wire::ATTACHMENTS)));
		assert!(target.ends_with("/a.pdf"));
	}

	#[test]
	fn the_copy_is_named_in_its_host_s_separators() {
		assert_eq!(
			remote_path("/home/me/.cache/tern/attachments/00ab", "notes.pdf"),
			PathBuf::from("/home/me/.cache/tern/attachments/00ab/notes.pdf")
		);
		assert_eq!(
			remote_path(r"C:\Users\me\00ab", "a b.pdf"),
			PathBuf::from(r"C:\Users\me\00ab\a b.pdf")
		);
		assert_eq!(
			remote_path(r"C:\Users\me", "proj/src/a.rs"),
			PathBuf::from(r"C:\Users\me\proj\src\a.rs")
		);
		assert_eq!(remote_path("/srv/", "proj/a.rs"), PathBuf::from("/srv/proj/a.rs"));
		assert_eq!(
			remote_path(r"C:\Users\me/.cache/tern/attachments/00ab", "x"),
			PathBuf::from(r"C:\Users\me/.cache/tern/attachments/00ab/x")
		);
	}
}
