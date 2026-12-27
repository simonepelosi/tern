//! Per-user URL-scheme and file-type registration with Launch Services
//! ([`crate::register_associations`]).
//!
//! Launch Services only knows what bundles declare (`CFBundleURLTypes`,
//! `CFBundleDocumentTypes`). An app running from a `.app` whose `Info.plist`
//! declares every scheme and file type is registered as is. Any other
//! process (an unbundled `cargo run` binary, or a bundle lacking some
//! declarations) gets a launcher bundle,
//! `~/Library/Application Support/<app id>/<Name>.app`, whose `Info.plist`
//! comes from [`info_plist`](crate::info_plist) (bundle id = the app id) and
//! whose executable is a symbolic link to the running binary: the process
//! Launch Services starts from it *is* the app, running as that bundle, so
//! the opens reach it through `application:openURLs:`
//! ([`Event::OpenUrl`](crate::Event::OpenUrl),
//! [`Event::OpenFiles`](crate::Event::OpenFiles)). When the app already runs
//! unbundled under [`single_instance`](crate::single_instance), that
//! launcher process is a second instance: [`launch_opens`] collects its
//! open requests as [`OPEN_URL_FLAG`]/[`OPEN_FILE_FLAG`] arguments, which
//! the handoff forwards to the running instance.
//!
//! Registering makes the bundle each scheme's default handler
//! (`NSWorkspace setDefaultApplicationAtURL:toOpenURLsWithScheme:`) after
//! recording the previous handlers in
//! `~/Library/Application Support/<app id>/previous-url-handlers`;
//! unregistering gives the schemes back to them and removes the launcher.

use std::{
	cell::{Cell, RefCell},
	path::PathBuf,
	time::{Duration, Instant},
};
#[cfg(feature = "associations")]
use std::{ffi::c_void, fs, io, path::Path};

#[cfg(feature = "associations")]
use block2::RcBlock;
use objc2::{
	DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
	rc::Retained,
	runtime::{AnyObject, ProtocolObject},
};
#[cfg(feature = "associations")]
use objc2_app_kit::NSWorkspace;
use objc2_app_kit::{
	NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSEventMask,
};
use objc2_foundation::{
	NSArray, NSDate, NSDefaultRunLoopMode, NSDictionary, NSNotification, NSObject, NSObjectProtocol,
	NSURL, NSUserDefaults, ns_string,
};
#[cfg(feature = "associations")]
use objc2_foundation::{NSBundle, NSError, NSHomeDirectory, NSRunLoop, NSString};

#[cfg(feature = "associations")]
use crate::{AppIdentity, Associations, FileType, HostError, plist::FOLDER_UTI};
use crate::{OPEN_FILE_FLAG, OPEN_URL_FLAG};

/// Version written into a launcher's `Info.plist`.
#[cfg(feature = "associations")]
const LAUNCHER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Launch Services' registration tool, used to forget a removed launcher.
#[cfg(feature = "associations")]
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/\
                          LaunchServices.framework/Support/lsregister";

/// Name of the previous-handlers file in the app's support directory.
#[cfg(feature = "associations")]
const SNAPSHOT_FILE: &str = "previous-url-handlers";

/// First line of the previous-handlers file.
#[cfg(feature = "associations")]
const SNAPSHOT_HEADER: &str = "stencil previous-url-handlers 1";

/// How long a default-handler change may take (it may wait for the user to
/// confirm it).
#[cfg(feature = "associations")]
const SET_DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a launched bundle waits for the open request it was started
/// with.
const LAUNCH_OPENS_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(feature = "associations")]
#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
	/// Registers the bundle at `url` (a `CFURLRef`) with Launch Services,
	/// updating an existing registration when `update` is nonzero.
	fn LSRegisterURL(url: *const c_void, update: u8) -> i32;
}

/// See [`crate::register_associations`].
#[cfg(feature = "associations")]
pub fn register(app: &AppIdentity, associations: &Associations) -> Result<(), HostError> {
	for scheme in &associations.schemes {
		if !valid_scheme(&scheme.scheme) {
			return Err(HostError::Failed(stencil_i18n::tr!(
				"association_error.invalid_url_scheme",
				scheme = &scheme.scheme
			)));
		}
	}
	let home = home();
	let bundle = match declaring_bundle(associations) {
		Some(bundle) => bundle,
		None => write_launcher(&home, app, associations)
			.map_err(|error| failed("creating the launcher", &error))?,
	};
	let bundle_url = NSURL::from_file_path(&bundle).ok_or_else(|| {
		HostError::Failed(stencil_i18n::tr!("shell.invalid_path", path = bundle.to_string_lossy()))
	})?;
	let bundle_ref: &AnyObject = &bundle_url;
	// SAFETY: NSURL is toll-free bridged to CFURL; the URL outlives the call.
	let status = unsafe { LSRegisterURL(std::ptr::from_ref(bundle_ref).cast(), 1) };
	if status != 0 {
		return Err(HostError::Failed(format!(
			"Launch Services refused to register {} (OSStatus {status})",
			bundle.display()
		)));
	}
	if associations.schemes.is_empty() {
		return Ok(());
	}
	let ours = our_bundle_ids(app);
	let path = snapshot_path(&home, app);
	let mut snapshot = read_snapshot(&path);
	let before = snapshot.len();
	for scheme in &associations.schemes {
		if snapshot.iter().any(|(known, _)| *known == scheme.scheme) {
			continue;
		}
		let current = handler_for_scheme(&scheme.scheme);
		if current
			.as_ref()
			.is_some_and(|handler| ours.contains(&handler.bundle_id))
		{
			continue;
		}
		snapshot.push((scheme.scheme.clone(), current));
	}
	if snapshot.len() != before {
		write_snapshot(&path, &snapshot)
			.map_err(|error| failed("recording the previous handlers", &error))?;
	}
	for scheme in &associations.schemes {
		set_default_handler(&bundle_url, &scheme.scheme)?;
	}
	Ok(())
}

/// See [`crate::unregister_associations`]. Schemes with a recorded previous
/// handler go back to it; the launcher bundle, if any, is unregistered and
/// removed. An app registered from its own bundle keeps its declarations:
/// Launch Services may still pick it for schemes nobody else handles.
#[cfg(feature = "associations")]
pub fn unregister(app: &AppIdentity, associations: &Associations) -> Result<(), HostError> {
	let home = home();
	let path = snapshot_path(&home, app);
	let mut snapshot = read_snapshot(&path);
	let mut result = Ok(());
	for scheme in &associations.schemes {
		let Some(index) = snapshot
			.iter()
			.position(|(known, _)| *known == scheme.scheme)
		else {
			continue;
		};
		let (_, previous) = snapshot.remove(index);
		let Some(previous) = previous else { continue };
		let restored = previous_application(&previous)
			.ok_or_else(|| {
				HostError::Failed(format!(
					"the previous {} handler {} is gone",
					scheme.scheme, previous.bundle_id
				))
			})
			.and_then(|url| set_default_handler(&url, &scheme.scheme));
		if let Err(error) = restored {
			result = result.and(Err(error));
		}
	}
	let written = if snapshot.is_empty() {
		remove_if_present(&path)
	} else {
		write_snapshot(&path, &snapshot)
	};
	if let Err(error) = written {
		let error = failed("updating the previous handlers", &error);
		result = result.and(Err(error));
	}
	let launcher = launcher_path(&home, app);
	if launcher.exists() {
		// Forgetting it first keeps Launch Services from offering a dangling
		// registration; removing it matters more than the tool's verdict.
		let unregistered = std::process::Command::new(LSREGISTER)
			.arg("-u")
			.arg(&launcher)
			.status();
		match unregistered {
			Ok(status) if status.success() => {},
			Ok(status) => tracing::warn!(%status, "lsregister -u failed"),
			Err(error) => tracing::warn!(error = %error, "cannot run lsregister"),
		}
		if let Err(error) = fs::remove_dir_all(&launcher) {
			let error = failed("removing the launcher", &error);
			result = result.and(Err(error));
		}
	}
	// The support directory goes once nothing else lives in it.
	let _ = fs::remove_dir(support_dir(&home, app));
	result
}

/// See [`crate::is_default_for_scheme`]: the application Launch Services
/// opens `scheme:` URLs with has the app's id (or, bundled, the running
/// bundle's id).
#[cfg(feature = "associations")]
pub fn is_default_for_scheme(app: &AppIdentity, scheme: &str) -> bool {
	handler_for_scheme(scheme)
		.is_some_and(|handler| our_bundle_ids(app).contains(&handler.bundle_id))
}

/// The open requests this process was launched with, as [`OPEN_URL_FLAG`]
/// and [`OPEN_FILE_FLAG`] arguments: for a second instance forwarding its
/// launch to the primary one.
///
/// Launch Services hands a bundle it starts to open URLs or files the
/// requests as an Apple event, not as arguments. Only a process running
/// from a bundle, on the main thread, looks for one: it finishes launching
/// AppKit (without a Dock icon) and handles events until
/// `application:openURLs:` arrives or launching completes without one (at
/// most two seconds). Anything else returns nothing at once.
pub fn launch_opens() -> Vec<String> {
	let Some(mtm) = MainThreadMarker::new() else {
		return Vec::new();
	};
	if running_bundle().is_none() {
		return Vec::new();
	}
	// Like the primary (`app_events::install`): the arguments are forwarded
	// as they are, AppKit must not turn them into open requests too.
	let no: &AnyObject = ns_string!("NO");
	let defaults = NSDictionary::from_slices(&[ns_string!("NSTreatUnknownArgumentsAsOpen")], &[no]);
	// SAFETY: string keys to property-list values, as `registerDefaults:`
	// expects.
	unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&defaults) };
	let app = NSApplication::sharedApplication(mtm);
	app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
	let collector = LaunchCollector::new(mtm);
	app.setDelegate(Some(ProtocolObject::from_ref(&*collector)));
	app.finishLaunching();
	let deadline = Instant::now() + LAUNCH_OPENS_TIMEOUT;
	while !collector.ivars().done.get() && Instant::now() < deadline {
		objc2::rc::autoreleasepool(|_| {
			let until = NSDate::dateWithTimeIntervalSinceNow(0.05);
			// SAFETY: an immutable Foundation constant.
			let mode = unsafe { NSDefaultRunLoopMode };
			if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
				NSEventMask::Any,
				Some(&until),
				mode,
				true,
			) {
				app.sendEvent(&event);
			}
		});
	}
	app.setDelegate(None);
	COLLECTED.set(Some(collector.ivars().opens.take()));
	collector.ivars().args.take()
}

type LaunchOpens = Vec<Retained<NSArray<NSURL>>>;

thread_local! {
	/// A successful handoff exits. On refusal this process runs instead,
	/// after AppKit has already sent its launch notifications and opens.
	static COLLECTED: Cell<Option<LaunchOpens>> = const { Cell::new(None) };
}

/// The original open events if this thread already finished launching,
/// including an empty list for a launch without a document or URL.
pub(super) fn take_collected() -> Option<LaunchOpens> {
	COLLECTED.take()
}

/// Instance variables of [`LaunchCollector`].
struct LaunchCollectorIvars {
	/// The open requests as arguments.
	args:  RefCell<Vec<String>>,
	/// The original events, for a launch the other process does not take.
	opens: RefCell<LaunchOpens>,
	/// Whether the open request arrived or launching finished.
	done:  Cell<bool>,
}

define_class!(
	// SAFETY:
	// - NSObject has no subclassing requirements.
	// - `LaunchCollector` does not implement `Drop`.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = LaunchCollectorIvars]
	struct LaunchCollector;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for LaunchCollector {}

	// SAFETY: the method signatures match `NSApplicationDelegate`.
	unsafe impl NSApplicationDelegate for LaunchCollector {
		#[unsafe(method(applicationDidFinishLaunching:))]
		fn did_finish_launching(&self, _notification: &NSNotification) {
			self.ivars().done.set(true);
		}

		#[unsafe(method(application:openURLs:))]
		fn application_open_urls(&self, _sender: &NSApplication, urls: &NSArray<NSURL>) {
			self.ivars().opens.borrow_mut().push(urls.retain());
			let mut args = self.ivars().args.borrow_mut();
			for url in urls {
				if url.isFileURL()
					&& let Some(path) = url.filePathURL().and_then(|url| url.to_file_path())
				{
					args.push(OPEN_FILE_FLAG.to_owned());
					args.push(path.to_string_lossy().into_owned());
				} else if let Some(text) = url.absoluteString() {
					args.push(OPEN_URL_FLAG.to_owned());
					args.push(text.to_string());
				}
			}
			self.ivars().done.set(true);
		}
	}
);

impl LaunchCollector {
	/// An empty collector.
	fn new(mtm: MainThreadMarker) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(LaunchCollectorIvars {
			args:  RefCell::new(Vec::new()),
			opens: RefCell::new(Vec::new()),
			done:  Cell::new(false),
		});
		// SAFETY: `init` is NSObject's designated initializer.
		unsafe { msg_send![super(this), init] }
	}
}

/// An application that handled a scheme before the app took it.
#[cfg(feature = "associations")]
#[derive(Clone, Debug, PartialEq, Eq)]
struct Previous {
	/// Its bundle id.
	bundle_id: String,
	/// Where it was.
	path:      PathBuf,
}

/// The recorded previous handler of each scheme the app took (`None`: it
/// had none).
#[cfg(feature = "associations")]
type Snapshot = Vec<(String, Option<Previous>)>;

/// The user's home directory.
#[cfg(feature = "associations")]
fn home() -> PathBuf {
	PathBuf::from(NSHomeDirectory().to_string())
}

/// `~/Library/Application Support/<app id>`.
#[cfg(feature = "associations")]
fn support_dir(home: &Path, app: &AppIdentity) -> PathBuf {
	home.join("Library/Application Support").join(&app.id)
}

/// The launcher bundle: `<support dir>/<Name>.app`.
#[cfg(feature = "associations")]
fn launcher_path(home: &Path, app: &AppIdentity) -> PathBuf {
	let name: String = app
		.name
		.chars()
		.map(|ch| {
			if ch == '/' || ch == ':' || ch.is_control() {
				'-'
			} else {
				ch
			}
		})
		.collect();
	let name = name.trim_start_matches('.');
	let name = if name.trim().is_empty() {
		app.id.as_str()
	} else {
		name
	};
	support_dir(home, app).join(format!("{name}.app"))
}

/// Where the previous handlers are recorded.
#[cfg(feature = "associations")]
fn snapshot_path(home: &Path, app: &AppIdentity) -> PathBuf {
	support_dir(home, app).join(SNAPSHOT_FILE)
}

/// Whether `scheme` is a valid URL scheme: a lowercase ASCII letter, then
/// lowercase letters, digits, `+`, `-` and `.`.
#[cfg(feature = "associations")]
fn valid_scheme(scheme: &str) -> bool {
	let mut bytes = scheme.bytes();
	bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
		&& bytes.all(|byte| {
			byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.')
		})
}

/// The bundle ids that count as the app: its id and, running from a
/// bundle, that bundle's id.
#[cfg(feature = "associations")]
fn our_bundle_ids(app: &AppIdentity) -> Vec<String> {
	let mut ids = vec![app.id.clone()];
	if let Some((_, id)) = running_bundle() {
		ids.push(id);
	}
	ids
}

/// The `.app` the process runs from and its bundle id, if any.
fn running_bundle() -> Option<(PathBuf, String)> {
	let bundle = super::main_bundle()?;
	let id = bundle.bundleIdentifier()?.to_string();
	let path = PathBuf::from(bundle.bundlePath().to_string());
	path
		.extension()
		.is_some_and(|ext| ext == "app")
		.then_some((path, id))
}

/// The running bundle, if its `Info.plist` declares all of `associations`.
#[cfg(feature = "associations")]
fn declaring_bundle(associations: &Associations) -> Option<PathBuf> {
	let (path, _) = running_bundle()?;
	let bundle = super::main_bundle()?;
	let schemes =
		info_strings(&bundle, ns_string!("CFBundleURLTypes"), &[ns_string!("CFBundleURLSchemes")]);
	let types = info_strings(&bundle, ns_string!("CFBundleDocumentTypes"), &[
		ns_string!("LSItemContentTypes"),
		ns_string!("CFBundleTypeExtensions"),
	]);
	declares(&schemes, &types, associations).then_some(path)
}

/// Every string in the `fields` arrays of the dictionaries in the main
/// bundle's `key` array.
#[cfg(feature = "associations")]
fn info_strings(bundle: &NSBundle, key: &NSString, fields: &[&NSString]) -> Vec<String> {
	let mut out = Vec::new();
	let Some(entries) = bundle
		.objectForInfoDictionaryKey(key)
		.and_then(|value| value.downcast::<NSArray>().ok())
	else {
		return out;
	};
	for entry in &entries {
		let Some(entry) = entry.downcast_ref::<NSDictionary>() else {
			continue;
		};
		for field in fields {
			let field: &AnyObject = field;
			let Some(values) = entry
				.objectForKey(field)
				.and_then(|value| value.downcast::<NSArray>().ok())
			else {
				continue;
			};
			out.extend(
				values
					.iter()
					.filter_map(|value| value.downcast_ref::<NSString>().map(ToString::to_string)),
			);
		}
	}
	out
}

/// Whether a bundle declaring URL `schemes` and document types by
/// `types` (UTIs and extensions) covers `associations`: every scheme, every
/// defined type's UTI, every other type's extensions, and for folders
/// [`FOLDER_UTI`] (all compared without case).
#[cfg(feature = "associations")]
fn declares(schemes: &[String], types: &[String], associations: &Associations) -> bool {
	let has =
		|list: &[String], wanted: &str| list.iter().any(|item| item.eq_ignore_ascii_case(wanted));
	let covers_type = |kind: &FileType| match &kind.uti {
		Some(uti) => has(types, uti),
		None => kind.extensions.iter().all(|ext| has(types, ext)),
	};
	associations
		.schemes
		.iter()
		.all(|scheme| has(schemes, &scheme.scheme))
		&& associations.file_types.iter().all(covers_type)
		&& (!associations.folders || has(types, FOLDER_UTI))
}

/// Writes (or refreshes) the launcher bundle for the running binary and
/// returns its path.
#[cfg(feature = "associations")]
fn write_launcher(
	home: &Path,
	app: &AppIdentity,
	associations: &Associations,
) -> io::Result<PathBuf> {
	let binary = std::env::current_exe()?.canonicalize()?;
	let executable = binary
		.file_name()
		.map(|name| name.to_string_lossy().into_owned())
		.ok_or_else(|| io::Error::other("the executable has no name"))?;
	let bundle = launcher_path(home, app);
	let layout = LauncherLayout::new(&bundle, &executable);
	fs::create_dir_all(&layout.executable_dir)?;
	fs::create_dir_all(&layout.resources)?;
	let icon = app.icon.map(|_| executable.as_str());
	write_if_changed(
		&layout.info_plist,
		crate::info_plist(app, associations, &executable, LAUNCHER_VERSION, icon).as_bytes(),
	)?;
	if let Some(icon) = app.icon {
		write_if_changed(&layout.resources.join(format!("{executable}.icns")), icon.icns)?;
	}
	// Vec2 the executable at the binary (again, after it moved).
	if fs::read_link(&layout.executable).ok().as_deref() != Some(binary.as_path()) {
		remove_if_present(&layout.executable)?;
		stencil_os::fs::symlink(&binary, &layout.executable, stencil_os::fs::LinkTo::File)?;
	}
	for icon in associations
		.file_types
		.iter()
		.filter_map(|kind| kind.icon.as_ref())
	{
		if let Some(name) = icon.file_name() {
			fs::copy(icon, layout.resources.join(name))?;
		}
	}
	Ok(bundle)
}

/// The files of a launcher bundle.
#[cfg(feature = "associations")]
#[derive(Debug, PartialEq, Eq)]
struct LauncherLayout {
	/// `Contents/Info.plist`.
	info_plist:     PathBuf,
	/// `Contents/MacOS`.
	executable_dir: PathBuf,
	/// `Contents/MacOS/<executable>`: the link to the binary.
	executable:     PathBuf,
	/// `Contents/Resources`: the app and document icons.
	resources:      PathBuf,
}

#[cfg(feature = "associations")]
impl LauncherLayout {
	/// The layout of `bundle` whose executable is named `executable`.
	fn new(bundle: &Path, executable: &str) -> Self {
		let contents = bundle.join("Contents");
		let executable_dir = contents.join("MacOS");
		Self {
			info_plist: contents.join("Info.plist"),
			executable: executable_dir.join(executable),
			executable_dir,
			resources: contents.join("Resources"),
		}
	}
}

/// Writes `bytes` to `path` unless it already holds them.
#[cfg(feature = "associations")]
fn write_if_changed(path: &Path, bytes: &[u8]) -> io::Result<()> {
	if fs::read(path).is_ok_and(|current| current == bytes) {
		return Ok(());
	}
	fs::write(path, bytes)
}

/// Removes the file or link at `path`, if any.
#[cfg(feature = "associations")]
fn remove_if_present(path: &Path) -> io::Result<()> {
	match fs::remove_file(path) {
		Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
		_ => Ok(()),
	}
}

/// The recorded previous handlers (none when unreadable).
#[cfg(feature = "associations")]
fn read_snapshot(path: &Path) -> Snapshot {
	fs::read_to_string(path).map_or_default(|text| parse_snapshot(&text))
}

/// Records the previous handlers (atomically: through a renamed temporary
/// file).
#[cfg(feature = "associations")]
fn write_snapshot(path: &Path, snapshot: &Snapshot) -> io::Result<()> {
	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	let temporary = path.with_extension("tmp");
	fs::write(&temporary, format_snapshot(snapshot))?;
	fs::rename(&temporary, path)
}

/// The previous-handlers file: a header line, then one
/// `scheme⇥bundle id⇥path` line per scheme (empty fields: no handler).
/// Handlers whose id or path would break the format are left out.
#[cfg(feature = "associations")]
fn format_snapshot(snapshot: &Snapshot) -> String {
	let mut out = format!("{SNAPSHOT_HEADER}\n");
	for (scheme, previous) in snapshot {
		out.push_str(scheme);
		out.push('\t');
		if let Some(previous) = previous {
			let path = previous.path.to_string_lossy();
			if !previous.bundle_id.contains(['\t', '\n']) && !path.contains(['\t', '\n']) {
				out.push_str(&previous.bundle_id);
				out.push('\t');
				out.push_str(&path);
			}
		}
		out.push('\n');
	}
	out
}

/// Parses [`format_snapshot`]'s output; anything else (another header,
/// malformed lines) records nothing.
#[cfg(feature = "associations")]
fn parse_snapshot(text: &str) -> Snapshot {
	let mut lines = text.lines();
	if lines.next() != Some(SNAPSHOT_HEADER) {
		return Vec::new();
	}
	lines
		.filter_map(|line| {
			let mut fields = line.splitn(3, '\t');
			let scheme = fields.next().filter(|scheme| valid_scheme(scheme))?;
			let bundle_id = fields.next().unwrap_or_default();
			let path = fields.next().unwrap_or_default();
			let previous = (!bundle_id.is_empty() && !path.is_empty())
				.then(|| Previous { bundle_id: bundle_id.to_owned(), path: PathBuf::from(path) });
			Some((scheme.to_owned(), previous))
		})
		.collect()
}

/// The application Launch Services opens `scheme:` URLs with.
#[cfg(feature = "associations")]
fn handler_for_scheme(scheme: &str) -> Option<Previous> {
	let url = NSURL::URLWithString(&NSString::from_str(&format!("{scheme}:")))?;
	let app = NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&url)?;
	let bundle_id = NSBundle::bundleWithURL(&app)?
		.bundleIdentifier()?
		.to_string();
	Some(Previous { bundle_id, path: app.to_file_path()? })
}

/// Where a previous handler is now: its recorded path while that still is
/// the same application, else wherever Launch Services finds its id.
#[cfg(feature = "associations")]
fn previous_application(previous: &Previous) -> Option<Retained<NSURL>> {
	let recorded = NSURL::from_file_path(&previous.path).filter(|url| {
		NSBundle::bundleWithURL(url)
			.and_then(|bundle| bundle.bundleIdentifier())
			.is_some_and(|id| id.to_string() == previous.bundle_id)
	});
	recorded.or_else(|| {
		NSWorkspace::sharedWorkspace()
			.URLForApplicationWithBundleIdentifier(&NSString::from_str(&previous.bundle_id))
	})
}

/// Makes the application at `app` the default handler of `scheme`, waiting
/// (running the main run loop when called on the main thread) for Launch
/// Services to confirm.
#[cfg(feature = "associations")]
fn set_default_handler(app: &NSURL, scheme: &str) -> Result<(), HostError> {
	let (sender, receiver) = flume::unbounded();
	let handler = RcBlock::new(move |error: *mut NSError| {
		// SAFETY: the handler receives nil or a valid NSError.
		let error = unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
		if let Some(message) = &error {
			tracing::warn!(error = %message, "setting the default handler failed");
		}
		let _ = sender.send(error);
	});
	NSWorkspace::sharedWorkspace()
		.setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
			app,
			&NSString::from_str(scheme),
			Some(&handler),
		);
	let main = MainThreadMarker::new().is_some();
	let deadline = Instant::now() + SET_DEFAULT_TIMEOUT;
	let outcome = loop {
		if main {
			// SAFETY: an immutable Foundation constant.
			let mode = unsafe { NSDefaultRunLoopMode };
			NSRunLoop::currentRunLoop()
				.runMode_beforeDate(mode, &NSDate::dateWithTimeIntervalSinceNow(0.05));
		}
		match receiver.recv_timeout(if main {
			Duration::ZERO
		} else {
			Duration::from_millis(50)
		}) {
			Ok(outcome) => break Some(outcome),
			Err(flume::RecvTimeoutError::Timeout) if Instant::now() < deadline => {},
			Err(_) => break None,
		}
	};
	match outcome {
		Some(None) => Ok(()),
		Some(Some(message)) => Err(HostError::Failed(stencil_i18n::tr!(
			"association_error.change_url_handler_failed",
			scheme = scheme,
			message = message
		))),
		None => {
			tracing::warn!("setting the default handler timed out");
			Err(HostError::Failed(stencil_i18n::tr!(
				"association_error.change_url_handler_timeout",
				scheme = scheme
			)))
		},
	}
}

/// A [`HostError::Failed`] for an I/O `error` while `doing` something.
#[cfg(feature = "associations")]
fn failed(doing: &str, error: &io::Error) -> HostError {
	HostError::Failed(format!("{doing}: {error}"))
}

#[cfg(all(test, feature = "associations"))]
mod tests {
	use super::*;
	use crate::{FileRole, UrlScheme};

	fn app() -> AppIdentity {
		AppIdentity {
			id:     String::from("so.stencil.example"),
			name:   String::from("Example"),
			icon:   None,
			bundle: crate::BundleConfig::DEFAULT,
		}
	}

	#[test]
	fn the_launcher_lives_in_the_apps_support_directory() {
		let home = Path::new("/Users/me");
		assert_eq!(
			launcher_path(home, &app()),
			PathBuf::from("/Users/me/Library/Application Support/so.stencil.example/Example.app")
		);
		assert_eq!(
			snapshot_path(home, &app()),
			PathBuf::from(
				"/Users/me/Library/Application Support/so.stencil.example/previous-url-handlers"
			)
		);
		let layout = LauncherLayout::new(&launcher_path(home, &app()), "example");
		let root = "/Users/me/Library/Application Support/so.stencil.example/Example.app/Contents";
		assert_eq!(layout.info_plist, PathBuf::from(format!("{root}/Info.plist")));
		assert_eq!(layout.executable, PathBuf::from(format!("{root}/MacOS/example")));
		assert_eq!(layout.resources, PathBuf::from(format!("{root}/Resources")));
	}

	#[test]
	fn names_that_are_not_file_names_still_make_one_bundle() {
		let home = Path::new("/h");
		let named = |name: &str| AppIdentity {
			id:     String::from("so.stencil.x"),
			name:   name.to_owned(),
			icon:   None,
			bundle: crate::BundleConfig::DEFAULT,
		};
		let bundle = |name: &str| {
			launcher_path(home, &named(name))
				.file_name()
				.map(|name| name.to_string_lossy().into_owned())
		};
		assert_eq!(bundle("A/B: C").as_deref(), Some("A-B- C.app"));
		assert_eq!(bundle("..").as_deref(), Some("so.stencil.x.app"));
		assert_eq!(bundle(" ").as_deref(), Some("so.stencil.x.app"));
	}

	#[test]
	fn previous_handlers_survive_the_file_format() {
		let snapshot = vec![
			(
				String::from("example"),
				Some(Previous {
					bundle_id: String::from("com.example.git"),
					path:      PathBuf::from("/Applications/Git Thing.app"),
				}),
			),
			(String::from("web+example"), None),
		];
		assert_eq!(parse_snapshot(&format_snapshot(&snapshot)), snapshot);
		// A handler the format cannot hold is recorded as none, not
		// corrupting the file.
		let odd = vec![(
			String::from("x"),
			Some(Previous { bundle_id: String::from("a"), path: PathBuf::from("/b\tc.app") }),
		)];
		assert_eq!(parse_snapshot(&format_snapshot(&odd)), vec![(String::from("x"), None)]);
	}

	#[test]
	fn foreign_or_damaged_snapshots_record_nothing() {
		assert!(parse_snapshot("").is_empty());
		assert!(parse_snapshot("something else\nexample\t\t\n").is_empty());
		let text = format!("{SNAPSHOT_HEADER}\nNot A Scheme\ta\t/b\nexample\t\t\n");
		assert_eq!(parse_snapshot(&text), vec![(String::from("example"), None)]);
	}

	#[test]
	fn a_bundle_must_declare_every_scheme_and_type() {
		let associations = Associations {
			schemes:    vec![UrlScheme {
				scheme: String::from("example"),
				name:   String::from("Example link"),
			}],
			file_types: vec![
				FileType {
					name:       String::from("Workspace"),
					extensions: vec![String::from("example")],
					mime_types: Vec::new(),
					role:       FileRole::Editor,
					uti:        Some(String::from("so.stencil.example.workspace")),
					icon:       None,
				},
				FileType {
					name:       String::from("Markdown"),
					extensions: vec![String::from("md"), String::from("markdown")],
					mime_types: Vec::new(),
					role:       FileRole::Viewer,
					uti:        None,
					icon:       None,
				},
			],
			folders:    true,
		};
		let strings = |items: &[&str]| {
			items
				.iter()
				.map(|item| (*item).to_owned())
				.collect::<Vec<_>>()
		};
		let types = strings(&["so.stencil.example.workspace", "MD", "markdown", "public.folder"]);
		assert!(declares(&strings(&["Example"]), &types, &associations));
		assert!(
			!declares(&strings(&["example"]), &types[..3], &associations),
			"folders declared by public.folder"
		);
		assert!(!declares(&strings(&["other"]), &types, &associations));
		assert!(!declares(
			&strings(&["example"]),
			&strings(&["so.stencil.example.workspace", "md"]),
			&associations
		));
		// A defined type is declared by its UTI, not its extension.
		assert!(!declares(
			&strings(&["example"]),
			&strings(&["example", "md", "markdown"]),
			&associations
		));
		assert!(declares(&[], &[], &Associations::default()));
	}

	#[test]
	fn schemes_follow_the_url_grammar() {
		assert!(valid_scheme("example"));
		assert!(valid_scheme("web+example-1.x"));
		assert!(!valid_scheme(""));
		assert!(!valid_scheme("1example"));
		assert!(!valid_scheme("Example"));
		assert!(!valid_scheme("kra ken"));
	}
}
