//! Files downloads on the web. The file hub supplies bounded byte windows;
//! only browser Blob handles are retained between pieces.

use std::collections::VecDeque;

use js_sys::{Array, Reflect, Uint8Array};
use stencil_i18n::{Arg, tr};
use stencil_kit::{ToastLevel, toast_level};
use wasm_bindgen::JsValue;
use web_sys::{Blob, BlobPropertyBag};

use super::{Tern, file};
use crate::{
	files::wire::{EntryKind, Error, Stat},
	session::file::FileRef,
};

/// One file at a time, even when another download is requested mid-read.
#[derive(Default)]
pub(super) struct Queue {
	pending: VecDeque<FileRef>,
	active:  bool,
}

/// Queues files from a Files menu or palette command in selection order.
pub(super) fn enqueue(app: &mut Tern, files: Vec<FileRef>) {
	let queue = &mut app.tree.ops.downloads;
	queue.pending.extend(files);
	if !queue.active {
		next(app);
	}
}

fn next(app: &mut Tern) {
	let queue = &mut app.tree.ops.downloads;
	let path = queue.pending.pop_front();
	queue.active = path.is_some();
	let Some(path) = path else {
		return;
	};
	let target = path.clone();
	file::stat(app, &target, move |app, result| match result {
		Ok(stat) if stat.kind == EntryKind::File => {
			let name = path.name();
			let title = tr!("stage.transfer.downloading_2", j_label = name);
			toast_level(&mut app.ui, ToastLevel::Info, &title, "");
			let read = Read { path, stat, parts: Array::new(), at: 0, shown_at: app.ui.now };
			file::fetch_web_download(app, read);
		},
		Ok(_) => done(app, &path, Err(Error::NotFile.to_string())),
		Err(error) => done(app, &path, Err(error.to_string())),
	});
}

fn done(app: &mut Tern, path: &FileRef, result: Result<(), String>) {
	if let Err(error) = result {
		let host = app.session.host(path.host).map_or_else(
			|| tr!("stage.upload.the_other_host"),
			|host| std::borrow::Cow::Borrowed(host.name.as_str()),
		);
		let title = tr!(
			"stage.transfer.couldn_t_download_from",
			name = path.name(),
			j_host = AsRef::<str>::as_ref(&host),
		);
		toast_level(&mut app.ui, ToastLevel::Error, &title, &error);
	}
	next(app);
}

/// The browser parts and the metadata of the file when its read started.
pub(in crate::view) struct Read {
	path:     FileRef,
	stat:     Stat,
	parts:    Array,
	at:       u64,
	shown_at: f64,
}

fn changed() -> String {
	tr!("blocks.notebook.file_changed_on_disk").into_owned()
}

fn blob_error(error: JsValue) -> String {
	Reflect::get(&error, &JsValue::from_str("message"))
		.ok()
		.and_then(|m| m.as_string())
		.or_else(|| error.as_string())
		.unwrap_or_else(|| format!("{error:?}"))
}

impl Read {
	/// File and byte count for the hub request.
	pub(in crate::view) fn source(&self) -> (&FileRef, u64) {
		(&self.path, self.stat.size)
	}

	/// Validates the next hub piece and hands its payload to the browser.
	pub(in crate::view) fn piece(
		&mut self,
		offset: u64,
		bytes: &[u8],
		size: u64,
		last: bool,
	) -> Result<(), String> {
		let end = self
			.at
			.checked_add(bytes.len() as u64)
			.ok_or_else(changed)?;
		if offset != self.at
			|| size != self.stat.size
			|| end > size
			|| last != (end == size)
			|| (bytes.is_empty() && size != 0)
		{
			return Err(changed());
		}
		if !bytes.is_empty() {
			// SAFETY: the Blob constructor copies the view synchronously. No
			// wasm allocation can move its backing memory before it returns.
			let view = unsafe { Uint8Array::view(bytes) };
			let blob = Blob::new_with_u8_array_sequence(&Array::of1(&view));
			drop(view);
			let blob = blob.map_err(blob_error)?;
			self.parts.push(blob.as_ref());
		}
		self.at = end;
		Ok(())
	}

	/// Reports progress at most twice a second while the hub is reading.
	pub(in crate::view) fn progress(&mut self, now: f64) -> Option<(String, String)> {
		if now - self.shown_at < 500.0 {
			return None;
		}
		self.shown_at = now;
		let name = self.path.name();
		let title = tr!("stage.transfer.downloading_2", j_label = name);
		let human = stencil_editor::file::human_size;
		let (at, of) = (human(self.at), human(self.stat.size));
		let detail = tr!("stage.transfer.of_2", at = Arg::display(&at), of = Arg::display(&of));
		Some((title, detail))
	}

	/// Asks the browser to save a complete, unchanged file and starts the next.
	pub(in crate::view) fn finish(self, app: &mut Tern, result: Result<(), String>) {
		if let Err(error) = result {
			done(app, &self.path, Err(error));
			return;
		}
		// Each hub window opens the source afresh. Catch changes and stale
		// paths, including same-length edits visible in the modification time.
		let path = self.path.clone();
		file::stat(app, &path, move |app, result| {
			let requested = result.map_err(|error| error.to_string()).and_then(|stat| {
				if stat.kind != self.stat.kind
					|| stat.size != self.stat.size
					|| stat.mtime != self.stat.mtime
				{
					return Err(changed());
				}
				let options = BlobPropertyBag::new();
				options.set_type(stencil_filetype::mime::APPLICATION_OCTET_STREAM);
				let blob = Blob::new_with_blob_sequence_and_options(&self.parts, &options)
					.map_err(blob_error)?;
				stencil_platform::download_blob(self.path.name(), &blob)
			});
			done(app, &self.path, requested);
		});
	}
}
