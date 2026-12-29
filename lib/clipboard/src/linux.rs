//! A copy keeps its display connection alive until the next owner takes over.
//! Each read gets its own requestor, so even a paste from ourselves can wait
//! for data without starving the owner or receiving a previous read's events.

use std::{
	io,
	os::fd::RawFd,
	sync::Arc,
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use stencil_filetype::{
	clipboard::{CHAT_PICTURES, LINUX_TEXT, preferred},
	mime,
};
use stencil_thread::{Builder, Qos};

use crate::MAX_BYTES;

mod wayland;
mod x11;

const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
enum Read {
	Text,
	Picture,
}

impl Read {
	fn target<'a>(self, offered: impl Iterator<Item = &'a str> + Clone) -> Option<&'a str> {
		match self {
			Self::Text => preferred(offered, &LINUX_TEXT),
			Self::Picture => {
				// File managers can include an icon alongside their copied paths.
				if preferred(offered.clone(), &[
					mime::TEXT_URI_LIST,
					mime::X_SPECIAL_GNOME_COPIED_FILES,
					"application/x-kde-cutselection",
				])
				.is_some()
				{
					return None;
				}
				CHAT_PICTURES
					.iter()
					.find_map(|picture| preferred(offered.clone(), picture.kind.mimes()))
			},
		}
	}
}

enum Request {
	Read(Read),
	Copy(Arc<str>),
}

enum Reply {
	Data(Option<Vec<u8>>),
	Owner(Box<dyn FnOnce() -> io::Result<()>>),
}

pub(super) fn set_text(text: &str) -> io::Result<()> {
	if text.len() > MAX_BYTES {
		return Err(too_large());
	}
	request(Request::Copy(Arc::from(text))).map(drop)
}

pub(super) fn text() -> io::Result<Option<String>> {
	request(Request::Read(Read::Text))?
		.map(|bytes| {
			String::from_utf8(bytes)
				.map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.utf8_error()))
		})
		.transpose()
}

pub(super) fn picture() -> io::Result<Option<Vec<u8>>> {
	request(Request::Read(Read::Picture))
}

fn request(request: Request) -> io::Result<Option<Vec<u8>>> {
	// Besides the transfer deadlines, bound the display libraries' synchronous
	// connects and round trips. Don't pile up workers behind a wedged server.
	static ACTIVE: Mutex<()> = Mutex::new(());
	let (tx, rx) = flume::bounded(1);
	Builder::new("clipboard", Qos::User).spawn(move || {
		let result = ACTIVE.try_lock().ok_or_else(timeout).and_then(|_active| {
			let deadline = Instant::now() + TIMEOUT;
			let x11 = std::env::var_os("DISPLAY").is_some_and(|s| !s.is_empty());
			match wayland::connect() {
				Ok(wl) => {
					let reply = wl.request(&request, deadline)?;
					// Some XWayland bridges expose text only on X11. Never
					// replace a missing picture with an unrelated stale image.
					if !x11
						|| !matches!((&request, &reply), (Request::Read(Read::Text), Reply::Data(None)))
					{
						return Ok(reply);
					}
				},
				Err(err) if !x11 => return Err(err),
				Err(_) => {},
			}
			x11::request(request, deadline)
		});
		match result {
			Ok(Reply::Owner(serve)) => {
				if tx.send(Ok(None)).is_ok()
					&& let Err(error) = serve()
				{
					tracing::debug!(%error, "clipboard owner disconnected");
				}
			},
			Ok(Reply::Data(data)) => {
				let _ = tx.send(Ok(data));
			},
			Err(err) => {
				let _ = tx.send(Err(err));
			},
		}
	})?;
	rx.recv_timeout(TIMEOUT + Duration::from_millis(250))
		.map_err(|err| match err {
			flume::RecvTimeoutError::Timeout => timeout(),
			flume::RecvTimeoutError::Disconnected => io::Error::other("clipboard worker disconnected"),
		})?
}

fn too_large() -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, "clipboard exceeds the size limit")
}

fn timeout() -> io::Error {
	io::ErrorKind::TimedOut.into()
}

fn wait(fd: RawFd, events: i16, deadline: Instant) -> io::Result<()> {
	let mut entry = libc::pollfd { fd, events, revents: 0 };
	loop {
		let remaining = deadline
			.checked_duration_since(Instant::now())
			.ok_or_else(timeout)?;
		let millis = remaining.as_micros().div_ceil(1000) as i32;
		// SAFETY: one initialized entry; the caller holds its descriptor open.
		match unsafe { libc::poll(&raw mut entry, 1, millis) } {
			0 => return Err(timeout()),
			-1 => {
				let err = io::Error::last_os_error();
				if err.kind() != io::ErrorKind::Interrupted {
					return Err(err);
				}
			},
			_ => return Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::Read;

	#[test]
	fn copied_paths_hide_icons_but_not_text() {
		for paths in
			["text/uri-list", "x-special/gnome-copied-files", "application/x-kde-cutselection"]
		{
			let types = ["image/png", "UTF8_STRING", paths];
			assert_eq!(Read::Picture.target(types.into_iter()), None);
			assert_eq!(Read::Text.target(types.into_iter()), Some("UTF8_STRING"));
		}
	}

	#[test]
	fn keep_the_exact_key_for_the_preferred_picture() {
		let types = ["image/webp", "image/jpeg", "image/png; name=shot.png"];
		assert_eq!(Read::Picture.target(types.into_iter()), Some(types[2]));
	}
}
