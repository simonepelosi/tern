//! Desktop integration (Electron's `shell`): `NSWorkspace` opens URLs and
//! files, `open -R` reveals them in Finder, `NSBeep` plays the alert sound
//! (the Trash is [`stencil_os::trash`]).

use std::{
	path::{self, Path},
	process::Command,
	time::{Duration, Instant},
};

use objc2::rc::Retained;
use objc2_app_kit::{NSBeep, NSWorkspace};
use objc2_foundation::{NSString, NSURL};
use stencil_os::bounded::{self, Bounded};

use crate::{HostError, OpenTarget};

/// How long Finder may take to show a revealed item, its launch included.
const REVEAL_TIMEOUT: Duration = Duration::from_secs(60);

impl OpenTarget<'_> {
	/// Opens the target on this worker thread. Both the handler lookup and
	/// `openURL:` are thread-safe; no Cocoa objects leave the pool.
	pub fn open(self) -> Result<(), HostError> {
		objc2::rc::autoreleasepool(|_| match self {
			Self::Url(url) => open_url(url),
			Self::Path(path) => open_path(path),
			Self::Reveal(path) => reveal_path(path),
		})
	}
}

/// Opens `url` in its default app (browser, mail client, a custom scheme's
/// handler).
pub fn open_url(url: &str) -> Result<(), HostError> {
	let _span = tracing::debug_span!("open_url").entered();
	let parsed = NSURL::URLWithString(&NSString::from_str(url))
		.filter(|parsed| parsed.scheme().is_some())
		.ok_or_else(|| HostError::Failed(stencil_i18n::tr!("shell.invalid_url", url = url)))?;
	let workspace = NSWorkspace::sharedWorkspace();
	// Asked first: `openURL` of a scheme no app claims puts up a modal "no
	// application set to open the URL" alert per call (a file's alert, which
	// offers to choose an app, stays).
	if !parsed.isFileURL() && workspace.URLForApplicationToOpenURL(&parsed).is_none() {
		tracing::debug!("no application opens the url");
		return Err(HostError::Failed(stencil_i18n::tr!("shell.no_application", target = url)));
	}
	if workspace.openURL(&parsed) {
		Ok(())
	} else {
		tracing::debug!("no application could open the url");
		Err(HostError::Failed(stencil_i18n::tr!("shell.no_application", target = url)))
	}
}

/// Opens `path` with its default app.
pub fn open_path(path: &Path) -> Result<(), HostError> {
	let _span = tracing::debug_span!("open_path").entered();
	check_exists(path)?;
	let url = file_url(path)?;
	if NSWorkspace::sharedWorkspace().openURL(&url) {
		Ok(())
	} else {
		tracing::debug!(path = %path.display(), "no application could open the path");
		Err(HostError::Failed(stencil_i18n::tr!(
			"shell.no_application",
			target = path.to_string_lossy()
		)))
	}
}

/// Shows `path` selected in a Finder window, waiting for Finder to answer.
///
/// Not `NSWorkspace activateFileViewerSelectingURLs:`, which has no thread to
/// wait on: it stalls the main one, and on any other macOS 26.4 may put up an
/// error window, which raises there. `open` keeps `AppKit` in a process of its
/// own.
pub fn reveal_path(path: &Path) -> Result<(), HostError> {
	let _span = tracing::debug_span!("reveal_path").entered();
	check_exists(path)?;
	// Absolute, so that no name reads as an option.
	let path = path::absolute(path)
		.map_err(|error| HostError::Failed(format!("{}: {error}", path.display())))?;
	let mut open = Command::new("/usr/bin/open");
	open.arg("-R").arg(&path);
	match bounded::output(open, None, Instant::now() + REVEAL_TIMEOUT, 4 << 10) {
		Ok(_) => Ok(()),
		Err(Bounded::NotFound) => Err(HostError::Unsupported),
		Err(Bounded::Failed(error)) => Err(HostError::Failed(format!("{}: {error}", path.display()))),
	}
}

/// Plays the system alert sound.
pub fn beep() {
	NSBeep();
}

/// Fails with the system's reason when `path` is missing or unreachable, which
/// `NSWorkspace` keeps to itself.
fn check_exists(path: &Path) -> Result<(), HostError> {
	std::fs::symlink_metadata(path)
		.map(drop)
		.map_err(|error| HostError::Failed(format!("{}: {error}", path.display())))
}

/// The file URL of `path`.
fn file_url(path: &Path) -> Result<Retained<NSURL>, HostError> {
	NSURL::from_file_path(path).ok_or_else(|| {
		HostError::Failed(stencil_i18n::tr!("shell.invalid_path", path = path.to_string_lossy()))
	})
}
