//! OLE drag and drop. The window's `IDropTarget` turns drags from other apps
//! (and this one) into [`Event::DragEnter`] … [`Event::Drop`], answered with
//! [`Host::set_drop_operation`](crate::Host::set_drop_operation);
//! [`Host::start_drag`](crate::Host::start_drag) builds a shell data object
//! with a drag image and runs `DoDragDrop` once the callback returns.
//!
//! OLE works on the window's thread, a single-threaded apartment that
//! [`init`] enters: the target is called from the message loop (from
//! `DoDragDrop`'s modal loop during this app's own drags), dispatches its
//! event synchronously and replies the app's answer as the `DROPEFFECT`.
//! When the app is mid-callback (re-entrancy) the event is queued and the
//! reply is the drag's previous answer. The shell's drag-image helper draws
//! the source's image while it is over the window.

use std::{
	cell::{Cell, OnceCell, RefCell},
	ffi::OsString,
	mem::ManuallyDrop,
	os::windows::ffi::{OsStrExt, OsStringExt},
	path::{self, PathBuf},
	ptr,
	rc::{Rc, Weak},
};

use stencil_clipboard::windows as clipboard;
use stencil_color::PremulRgba;
use stencil_input::Held;
use windows::Win32::{
	Foundation::{
		COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, E_POINTER,
		HGLOBAL, HWND, POINT, POINTL, S_OK, SIZE,
	},
	Graphics::Gdi::HBITMAP,
	System::{
		Com::{
			CLSCTX_INPROC_SERVER, CoCreateInstance, DVASPECT_CONTENT, FORMATETC, IDataObject,
			STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
		},
		Ole::{
			CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE,
			DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl,
			OleInitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
		},
		SystemServices::{
			MK_CONTROL, MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS,
		},
	},
	UI::Shell::{
		CLSID_DragDropHelper, DROPFILES, DragQueryFileW, HDROP, IDragSourceHelper, IDropTargetHelper,
		SHCreateDataObject, SHDRAGIMAGE,
	},
};
use windows_core::{BOOL, HRESULT, Ref, implement};
use windows_sys::{
	Win32::{
		Foundation::GlobalFree,
		Graphics::Gdi::{
			COLOR_HIGHLIGHT, COLOR_WINDOWTEXT, DeleteObject, GetSysColor, ScreenToClient,
		},
		System::{
			DataExchange::RegisterClipboardFormatW,
			Memory::{GlobalLock, GlobalSize, GlobalUnlock},
		},
	},
	core::w,
};

use super::{
	menu::{dib, resample, rgb},
	window::Shared,
};
use crate::{DVec2, DragData, DragKinds, DragOps, DropOp, Event, Image, Keymap, Modifiers};

/// `grfKeyState` bit of the Alt key (`MK_ALT`, drag and drop only).
const MK_ALT: u32 = 0x20;
/// `CLR_NONE`: the drag image has no color key (it has alpha).
const CLR_NONE: COLORREF = COLORREF(0xffff_ffff);
/// Side of the default drag image, in points.
const DEFAULT_IMAGE: f64 = 24.0;
/// Opacity of the default drag image (60%).
const DEFAULT_ALPHA: u8 = 153;
/// The operations and their effects, in the order a performed effect is
/// read (a move is reported over a copy).
const EFFECTS: [(DropOp, DROPEFFECT); 3] = [
	(DropOp::Move, DROPEFFECT_MOVE),
	(DropOp::Copy, DROPEFFECT_COPY),
	(DropOp::Link, DROPEFFECT_LINK),
];

/// Enters the single-threaded apartment OLE drag and drop needs, on the
/// window's thread before the window exists. Fails harmlessly when the
/// thread is already a multithreaded apartment: drops are then refused and
/// drags end at once, canceled.
pub fn init() {
	// SAFETY: initializes OLE for this thread, which runs the message loop
	// for the life of the process (never uninitialized).
	if let Err(e) = unsafe { OleInitialize(None) } {
		tracing::warn!(code = e.code().0, error = %e, "cannot initialize OLE");
	}
}

/// The drag over the window as last reported to the app.
#[derive(Clone, Copy, PartialEq)]
struct Over {
	/// Pointer position.
	pos:     DVec2,
	/// Modifier state.
	mods:    Modifiers,
	/// Operations the source allows.
	allowed: DragOps,
}

/// Registered clipboard formats drag and drop exchanges.
#[derive(Clone, Copy)]
struct Formats {
	/// `CFSTR_INETURLW`: one URL as UTF-16.
	url:       u16,
	/// `CFSTR_LOGICALPERFORMEDDROPEFFECT`: what a target did, as a DWORD.
	logical:   u16,
	/// `CFSTR_PERFORMEDDROPEFFECT`: what a target did, as a DWORD.
	performed: u16,
}

impl Formats {
	/// Registers (or looks up) the formats.
	fn register() -> Self {
		// SAFETY: registers named formats; 0 on failure, which no data
		// object offers.
		let format = |name| unsafe { RegisterClipboardFormatW(name) } as u16;
		Self {
			url:       format(w!("UniformResourceLocatorW")),
			logical:   format(w!("Logical Performed DropEffect")),
			performed: format(w!("Performed DropEffect")),
		}
	}
}

/// Drag-and-drop state of the window, shared by the window procedure, the
/// drop target and the [`Host`](crate::Host).
pub struct Drag {
	/// The drag over the window, from its enter until its leave or drop.
	over:      Cell<Option<Over>>,
	/// The `allowed` set of the [`Event::DragEnter`]/[`Event::DragOver`]
	/// being dispatched: answers count only then.
	answering: Cell<Option<DragOps>>,
	/// The app's answer for the drag over the window, replied again for
	/// unchanged and re-entrant `DragOver`s.
	answer:    Cell<Option<DropOp>>,
	/// A pointer press or pressed move is being dispatched: drags may start.
	sourcing:  Cell<bool>,
	/// The drag [`Host::start_drag`](crate::Host::start_drag) requested,
	/// run once the callback returns.
	pending:   RefCell<Option<Outgoing>>,
	/// The shell's helper drawing drag images over the window.
	helper:    OnceCell<IDropTargetHelper>,
	/// The registered formats.
	formats:   Formats,
}

impl Drag {
	/// No drag in either direction.
	pub fn new() -> Self {
		Self {
			over:      Cell::new(None),
			answering: Cell::new(None),
			answer:    Cell::new(None),
			sourcing:  Cell::new(false),
			pending:   RefCell::new(None),
			helper:    OnceCell::new(),
			formats:   Formats::register(),
		}
	}

	/// Registers the window of `shared` as a drop target (a no-op without
	/// OLE).
	pub fn register(shared: &Rc<Shared>) {
		// SAFETY: creates the shell's in-process drag-and-drop helper.
		let helper = unsafe {
			CoCreateInstance::<_, IDropTargetHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER)
		};
		match helper {
			Ok(helper) => {
				let _ = shared.drag.helper.set(helper);
			},
			Err(e) => tracing::debug!(error = %e, "no drag image helper for drops"),
		}
		let target: IDropTarget = Target { shared: Rc::downgrade(shared) }.into();
		// SAFETY: this thread's window; OLE keeps its own reference to the
		// target until `revoke`.
		match unsafe { RegisterDragDrop(HWND(shared.hwnd()), &target) } {
			Ok(()) => tracing::debug!("drop target registered"),
			Err(e) => {
				tracing::warn!(code = e.code().0, error = %e, "cannot register the drop target");
			},
		}
	}

	/// Unregisters the destroyed window's drop target and forgets drags in
	/// both directions.
	pub fn revoke(&self, hwnd: windows_sys::Win32::Foundation::HWND) {
		// SAFETY: the window registered in `register`; fails harmlessly when
		// it never was.
		if let Err(e) = unsafe { RevokeDragDrop(HWND(hwnd)) } {
			tracing::debug!(error = %e, "cannot revoke the drop target");
		}
		self.over.set(None);
		self.answer.set(None);
		self.pending.replace(None);
	}

	/// Before the app handles `event`: answers are taken for drags over the
	/// window (none yet: unanswered rejects), drags may start from pointer
	/// presses and pressed moves.
	pub fn enter_callback(&self, event: &Event) {
		let answering = match event {
			Event::DragEnter { allowed, .. } | Event::DragOver { allowed, .. } => Some(*allowed),
			_ => None,
		};
		if answering.is_some() {
			self.answer.set(None);
		}
		self.answering.set(answering);
		self.sourcing.set(matches!(
			event,
			Event::PointerDown { .. } | Event::PointerMove { pressed: true, .. }
		));
	}

	/// After the app handled the event [`enter_callback`](Self::enter_callback)
	/// saw.
	pub fn exit_callback(&self) {
		self.answering.set(None);
		self.sourcing.set(false);
	}

	/// [`Host::set_drop_operation`](crate::Host::set_drop_operation): an
	/// operation outside the event's `allowed` set rejects; a no-op outside
	/// drag events.
	pub fn set_answer(&self, op: Option<DropOp>) {
		if let Some(allowed) = self.answering.get() {
			self.answer.set(op.filter(|&op| allowed.contains(op)));
		}
	}

	/// Whether the event being dispatched may start a drag.
	pub const fn sourcing(&self) -> bool {
		self.sourcing.get()
	}

	/// Prepares the drag of `data` (with `image` at `scale` px per point) for
	/// held window `buttons` (bit per [`PointerButton`](crate::PointerButton):
	/// left 1, right 2, middle 4, back 8, forward 16), replacing one
	/// requested earlier in the callback. Returns whether none was pending
	/// (the caller defers the start).
	pub fn request(
		&self,
		data: &DragData,
		image: Option<(&Image, DVec2)>,
		allowed: DragOps,
		scale: f64,
		buttons: u8,
	) -> bool {
		let object = data_object(data, self.formats);
		if let Some(object) = &object {
			set_image(object, image, scale);
		}
		let outgoing =
			Outgoing { data: object, allowed: effects(allowed), buttons, formats: self.formats };
		self.pending.replace(Some(outgoing)).is_none()
	}

	/// The requested drag, taken for running.
	pub fn take_pending(&self) -> Option<Outgoing> {
		self.pending.take()
	}

	/// The effect replied for a drag allowing `allowed`: the app's answer, or
	/// none outside that set.
	fn reply(&self, allowed: DragOps) -> DROPEFFECT {
		self
			.answer
			.get()
			.filter(|&op| allowed.contains(op))
			.map_or(DROPEFFECT_NONE, drop_effect)
	}
}

/// A drag waiting for [`run`](Self::run).
pub struct Outgoing {
	/// The data object (`None` when the shell could not create one).
	data:        Option<IDataObject>,
	/// Effects the source allows.
	allowed:     DROPEFFECT,
	/// Window mouse buttons held when it started (bit per
	/// [`PointerButton`](crate::PointerButton)).
	pub buttons: u8,
	/// The registered formats.
	formats:     Formats,
}

impl Outgoing {
	/// Runs OLE's modal drag loop until the buttons are released (drop) or
	/// Esc is pressed (cancel). Returns the operation the target performed:
	/// the effect `DoDragDrop` returns, or for the shell's optimized moves
	/// (which return no effect) the logical effect the target stored on the
	/// data object; `None` when canceled, rejected or OLE failed.
	pub fn run(self) -> Option<DropOp> {
		let data = self.data?;
		let buttons = [(1, MK_LBUTTON), (2, MK_RBUTTON), (4, MK_MBUTTON)]
			.into_iter()
			.filter(|&(bit, _)| self.buttons & bit != 0)
			.fold(0, |mask, (_, flag)| mask | flag.0);
		let source: IDropSource = Source { buttons }.into();
		let mut performed = DROPEFFECT_NONE;
		let span = tracing::debug_span!("drag_source", buttons = self.buttons).entered();
		// SAFETY: runs OLE's modal loop on this apartment thread; `data`,
		// `source` and `performed` outlive the call.
		let result = unsafe { DoDragDrop(&data, &source, self.allowed, &mut performed) };
		drop(span);
		if result != DRAGDROP_S_DROP {
			if result == DRAGDROP_S_CANCEL {
				tracing::debug!("drag canceled");
			} else {
				tracing::warn!(code = result.0, "the drag failed");
			}
			return None;
		}
		let op = operation(performed)
			.or_else(|| stored_effect(&data, self.formats.logical))
			.or_else(|| stored_effect(&data, self.formats.performed));
		tracing::debug!(op = ?op, "drag dropped");
		op
	}
}

/// The drag source: drops when the buttons that started the drag are
/// released, cancels on Esc; the system's drag cursors.
#[implement(IDropSource)]
struct Source {
	/// `MK_*` bits of the buttons that started the drag.
	buttons: u32,
}

impl IDropSource_Impl for Source_Impl {
	fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
		if escape.as_bool() {
			DRAGDROP_S_CANCEL
		} else if keys.0 & self.buttons == 0 {
			DRAGDROP_S_DROP
		} else {
			S_OK
		}
	}

	fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
		DRAGDROP_S_USEDEFAULTCURSORS
	}
}

/// The window's drop target.
#[implement(IDropTarget)]
struct Target {
	/// The window's state (gone once the window closes).
	shared: Weak<Shared>,
}

impl IDropTarget_Impl for Target_Impl {
	fn DragEnter(
		&self,
		data: Ref<IDataObject>,
		keys: MODIFIERKEYS_FLAGS,
		pt: &POINTL,
		effect: *mut DROPEFFECT,
	) -> windows_core::Result<()> {
		let (Some(shared), false) = (self.shared.upgrade(), effect.is_null()) else {
			return Err(E_POINTER.into());
		};
		let drag = &shared.drag;
		// SAFETY: OLE passes a valid in/out effect: in, what the source allows.
		let allowed = operations(unsafe { *effect });
		let over = Over { pos: client_point(&shared, pt), mods: modifiers(keys), allowed };
		let kinds = data
			.as_ref()
			.map_or_default(|data| kinds(data, drag.formats));
		drag.over.set(Some(over));
		drag.answer.set(None);
		tracing::debug!(files = kinds.files, text = kinds.text, urls = kinds.urls, "drag entered");
		shared.dispatch(Event::DragEnter {
			pos: over.pos.as_vec2(),
			kinds,
			allowed,
			mods: over.mods,
		});
		let reply = drag.reply(allowed);
		// SAFETY: as above; out, the effect a drop here performs.
		unsafe { *effect = reply };
		if let (Some(helper), Some(data)) = (drag.helper.get(), data.as_ref()) {
			// SAFETY: shows the source's drag image over this window.
			let shown = unsafe { helper.DragEnter(HWND(shared.hwnd()), data, &screen(*pt), reply) };
			if let Err(e) = shown {
				tracing::debug!(error = %e, "cannot show the drag image");
			}
		}
		Ok(())
	}

	fn DragOver(
		&self,
		keys: MODIFIERKEYS_FLAGS,
		pt: &POINTL,
		effect: *mut DROPEFFECT,
	) -> windows_core::Result<()> {
		let (Some(shared), false) = (self.shared.upgrade(), effect.is_null()) else {
			return Err(E_POINTER.into());
		};
		let drag = &shared.drag;
		// SAFETY: OLE passes a valid in/out effect: in, what the source allows.
		let allowed = operations(unsafe { *effect });
		let over = Over { pos: client_point(&shared, pt), mods: modifiers(keys), allowed };
		// OLE also polls while nothing changes: only changes are reported.
		if drag.over.replace(Some(over)) != Some(over) {
			shared.dispatch(Event::DragOver { pos: over.pos.as_vec2(), allowed, mods: over.mods });
		}
		let reply = drag.reply(allowed);
		// SAFETY: as above; out, the effect a drop here performs.
		unsafe { *effect = reply };
		if let Some(helper) = drag.helper.get() {
			// SAFETY: moves the source's drag image.
			let _ = unsafe { helper.DragOver(&screen(*pt), reply) };
		}
		Ok(())
	}

	fn DragLeave(&self) -> windows_core::Result<()> {
		let Some(shared) = self.shared.upgrade() else {
			return Ok(());
		};
		let drag = &shared.drag;
		if let Some(helper) = drag.helper.get() {
			// SAFETY: hides the source's drag image.
			if let Err(e) = unsafe { helper.DragLeave() } {
				tracing::debug!(error = %e, "cannot hide the drag image");
			}
		}
		drag.answer.set(None);
		if drag.over.take().is_some() {
			tracing::debug!("drag left");
			shared.dispatch(Event::DragLeave);
		}
		Ok(())
	}

	fn Drop(
		&self,
		data: Ref<IDataObject>,
		_keys: MODIFIERKEYS_FLAGS,
		pt: &POINTL,
		effect: *mut DROPEFFECT,
	) -> windows_core::Result<()> {
		let (Some(shared), false) = (self.shared.upgrade(), effect.is_null()) else {
			return Err(E_POINTER.into());
		};
		let drag = &shared.drag;
		// SAFETY: OLE passes a valid in/out effect: in, what the source allows.
		let allowed = operations(unsafe { *effect });
		let op = drag.answer.take().filter(|&op| allowed.contains(op));
		let reply = op.map_or(DROPEFFECT_NONE, drop_effect);
		// SAFETY: as above; out, the effect the drop performed.
		unsafe { *effect = reply };
		if let (Some(helper), Some(data)) = (drag.helper.get(), data.as_ref()) {
			// SAFETY: ends the source's drag image over this window.
			if let Err(e) = unsafe { helper.Drop(data, &screen(*pt), reply) } {
				tracing::debug!(error = %e, "cannot end the drag image");
			}
		}
		let entered = drag.over.take().is_some();
		match (op, data.as_ref()) {
			(Some(op), Some(data)) => {
				let pos = client_point(&shared, pt);
				let data = read(data, drag.formats);
				tracing::debug!(
					op = ?op,
					files = data.files.len(),
					text = data.text.is_some(),
					urls = data.urls.len(),
					"dropped"
				);
				shared.dispatch(Event::Drop { pos: pos.as_vec2(), data, op });
			},
			_ if entered => {
				tracing::debug!("drop rejected");
				shared.dispatch(Event::DragLeave);
			},
			_ => {},
		}
		Ok(())
	}
}

/// Stencil modifiers of a drag's `grfKeyState` (the Windows key is not
/// part of it).
fn modifiers(keys: MODIFIERKEYS_FLAGS) -> Modifiers {
	let held = |flag: u32| keys.0 & flag != 0;
	Held { shift: held(MK_SHIFT.0), ctrl: held(MK_CONTROL.0), alt: held(MK_ALT), meta: false }
		.modifiers(Keymap::Pc)
}

/// A screen point (px) in view points of the window of `shared`.
fn client_point(shared: &Shared, pt: &POINTL) -> DVec2 {
	let mut client = windows_sys::Win32::Foundation::POINT { x: pt.x, y: pt.y };
	// SAFETY: converts a screen point for this thread's window.
	unsafe { ScreenToClient(shared.hwnd(), &mut client) };
	let scale = shared.scale.get();
	DVec2 { x: f64::from(client.x) / scale, y: f64::from(client.y) / scale }
}

/// A `POINTL` as the `POINT` the drag-image helper takes.
const fn screen(pt: POINTL) -> POINT {
	POINT { x: pt.x, y: pt.y }
}

/// The operations an effect set allows.
fn operations(effect: DROPEFFECT) -> DragOps {
	EFFECTS
		.into_iter()
		.filter(|&(_, flag)| effect.0 & flag.0 != 0)
		.fold(DragOps::NONE, |ops, (op, _)| ops.with(op))
}

/// The effect set of `ops`.
fn effects(ops: DragOps) -> DROPEFFECT {
	DROPEFFECT(
		EFFECTS
			.into_iter()
			.filter(|&(op, _)| ops.contains(op))
			.fold(0, |mask, (_, flag)| mask | flag.0),
	)
}

/// The effect of `op`.
const fn drop_effect(op: DropOp) -> DROPEFFECT {
	match op {
		DropOp::Copy => DROPEFFECT_COPY,
		DropOp::Move => DROPEFFECT_MOVE,
		DropOp::Link => DROPEFFECT_LINK,
	}
}

/// The operation a performed effect reports (`None` for none).
fn operation(effect: DROPEFFECT) -> Option<DropOp> {
	EFFECTS
		.into_iter()
		.find(|&(_, flag)| effect.0 & flag.0 != 0)
		.map(|(op, _)| op)
}

/// A request for `format` in global memory.
const fn format(format: u16) -> FORMATETC {
	FORMATETC {
		cfFormat: format,
		ptd:      ptr::null_mut(),
		dwAspect: DVASPECT_CONTENT.0,
		lindex:   -1,
		tymed:    TYMED_HGLOBAL.0 as u32,
	}
}

/// Global memory a data object rendered; released when dropped.
struct Medium(STGMEDIUM);

impl Medium {
	/// `data`'s `format` in global memory, if it offers it that way.
	fn get(data: &IDataObject, format_id: u16) -> Option<Self> {
		// SAFETY: asks the data object to render the format; the medium is
		// released by `Drop`.
		let medium = Self(unsafe { data.GetData(&format(format_id)) }.ok()?);
		(medium.0.tymed == TYMED_HGLOBAL.0 as u32).then_some(medium)
	}

	/// The global memory handle.
	const fn global(&self) -> HGLOBAL {
		// SAFETY: `get` checked the medium holds global memory.
		unsafe { self.0.u.hGlobal }
	}
}

impl Drop for Medium {
	fn drop(&mut self) {
		// SAFETY: releases the medium `GetData` returned, exactly once.
		unsafe { ReleaseStgMedium(&mut self.0) };
	}
}

/// Whether `data` offers `format` in global memory.
fn offers(data: &IDataObject, format_id: u16) -> bool {
	// SAFETY: a plain query of the data object.
	let offered = unsafe { data.QueryGetData(&format(format_id)) };
	offered == S_OK
}

/// What a drag carries, before the drop: the `CF_HDROP` file count and
/// whether text and a URL are offered.
fn kinds(data: &IDataObject, formats: Formats) -> DragKinds {
	let files = Medium::get(data, CF_HDROP.0).map_or_default(|medium| {
		// SAFETY: `CF_HDROP` global memory is an `HDROP`; index `u32::MAX`
		// asks for the count.
		unsafe { DragQueryFileW(HDROP(medium.global().0), u32::MAX, None) as usize }
	});
	DragKinds { files, text: offers(data, CF_UNICODETEXT.0), urls: offers(data, formats.url) }
}

/// The dropped files (`CF_HDROP`), text (`CF_UNICODETEXT`) and URL
/// (`CFSTR_INETURLW`).
fn read(data: &IDataObject, formats: Formats) -> DragData {
	let text = |format_id| {
		let medium = Medium::get(data, format_id)?;
		// SAFETY: the OLE medium owns this global block throughout the read.
		unsafe { clipboard::global_text(medium.global().0) }.ok()
	};
	DragData {
		files: Medium::get(data, CF_HDROP.0).map_or_default(|medium| files(HDROP(medium.global().0))),
		blobs: Vec::new(),
		text:  text(CF_UNICODETEXT.0),
		urls:  text(formats.url)
			.map(|url| url.trim().to_owned())
			.filter(|url| !url.is_empty())
			.into_iter()
			.collect(),
	}
}

/// The paths of an `HDROP`.
pub fn files(drop: HDROP) -> Vec<PathBuf> {
	// SAFETY: index `u32::MAX` asks for the count.
	let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
	(0..count)
		.filter_map(|index| {
			// SAFETY: without a buffer the length (without NUL) is returned.
			let len = unsafe { DragQueryFileW(drop, index, None) } as usize;
			let mut path = vec![0u16; len + 1];
			// SAFETY: `path` has room for the name and its NUL.
			let written = unsafe { DragQueryFileW(drop, index, Some(&mut path)) } as usize;
			(written > 0).then(|| PathBuf::from(OsString::from_wide(&path[..written.min(len)])))
		})
		.collect()
}

/// The DWORD effect a drop target stored under `format_id` on `data`.
fn stored_effect(data: &IDataObject, format_id: u16) -> Option<DropOp> {
	let medium = Medium::get(data, format_id)?;
	let global = medium.global().0;
	// SAFETY: the medium's global memory; checked for null and size below.
	let locked = unsafe { GlobalLock(global) }.cast::<u32>();
	if locked.is_null() {
		return None;
	}
	// SAFETY: the handle is valid while `medium` lives.
	let whole = unsafe { GlobalSize(global) } >= size_of::<u32>();
	// SAFETY: the locked block holds at least one DWORD when `whole`.
	let value = whole.then(|| unsafe { locked.read_unaligned() });
	// SAFETY: balances the `GlobalLock` above.
	unsafe { GlobalUnlock(global) };
	operation(DROPEFFECT(value?))
}

/// An empty shell data object (it takes any format through `SetData`, which
/// the drag-image helper relies on) holding `data`: files as `CF_HDROP`,
/// text as `CF_UNICODETEXT` (the URLs, one per line, without text), the
/// first URL as `CFSTR_INETURLW`. `None` when the shell cannot create one.
fn data_object(data: &DragData, formats: Formats) -> Option<IDataObject> {
	// SAFETY: no folder, items or inner object.
	let object: IDataObject = unsafe { SHCreateDataObject(None, None, None) }
		.inspect_err(|e| tracing::warn!(error = %e, "cannot create the drag data object"))
		.ok()?;
	if !data.files.is_empty() {
		set_global(&object, CF_HDROP.0, &drop_files(&data.files));
	}
	let urls;
	let text = match &data.text {
		Some(text) => Some(text.as_str()),
		None if !data.urls.is_empty() => {
			urls = data.urls.join("\n");
			Some(urls.as_str())
		},
		None => None,
	};
	if let Some(text) = text {
		set_global(&object, CF_UNICODETEXT.0, &clipboard::crlf_wide(text));
	}
	if let Some(url) = data.urls.first() {
		let wide: Vec<u16> = url.encode_utf16().chain([0]).collect();
		set_global(&object, formats.url, &wide);
	}
	Some(object)
}

/// Stores a copy of `items` on `object` as `format_id` in global memory.
fn set_global(object: &IDataObject, format_id: u16, items: &[u16]) {
	let Ok(memory) = clipboard::global_wide(items) else {
		return;
	};
	let medium = STGMEDIUM {
		tymed:          TYMED_HGLOBAL.0 as u32,
		u:              STGMEDIUM_0 { hGlobal: HGLOBAL(memory) },
		pUnkForRelease: ManuallyDrop::new(None),
	};
	// SAFETY: with `fRelease` the object owns `memory` once it accepts it.
	if let Err(e) = unsafe { object.SetData(&format(format_id), &medium, true) } {
		tracing::warn!(format = format_id, error = %e, "cannot store drag data");
		// SAFETY: the object did not take `memory`.
		unsafe { GlobalFree(memory) };
	}
}

/// A `CF_HDROP` block: a `DROPFILES` header (paths right after it, no
/// point, wide characters) followed by the absolute paths as NUL-terminated
/// UTF-16, ending with an extra NUL.
pub fn drop_files(paths: &[PathBuf]) -> Vec<u16> {
	const HEADER: usize = size_of::<DROPFILES>();
	const _: () = assert!(HEADER == 20, "DROPFILES is five packed DWORDs");
	// `pFiles`, `pt.x`, `pt.y`, `fNC`, `fWide`, as little-endian halves.
	let header = [HEADER as u32, 0, 0, 0, 1];
	let mut block: Vec<u16> = header
		.into_iter()
		.flat_map(|dword| [(dword & 0xffff) as u16, (dword >> 16) as u16])
		.collect();
	for path in paths {
		let path = path::absolute(path).unwrap_or_else(|_| path.clone());
		block.extend(path.as_os_str().encode_wide().chain([0]));
	}
	block.push(0);
	block
}

/// Attaches the drag image to `object` through the shell's drag-image
/// helper: `image` at `scale` px per point held at its point, or a small
/// translucent square in the highlight color held at its center.
fn set_image(object: &IDataObject, image: Option<(&Image, DVec2)>, scale: f64) {
	let px = |points: f64| (points * scale).round() as i32;
	let (width, height, pixels, grab) = if let Some((image, at)) = image {
		let points = |n: u32| f64::from(n) / image.scale.max(f64::MIN_POSITIVE);
		let (width, height) = (px(points(image.width)).max(1), px(points(image.height)).max(1));
		// SAFETY: plain system color query.
		let tint = rgb(unsafe { GetSysColor(COLOR_WINDOWTEXT) });
		let rect = (0, 0, width, height);
		let Some(pixels) = resample(image, width, height, rect, tint, PremulRgba::to_premul_rgba8)
		else {
			tracing::debug!("cannot resample the drag image");
			return;
		};
		(width, height, pixels, POINT { x: px(at.x), y: px(at.y) })
	} else {
		let side = px(DEFAULT_IMAGE).max(1);
		// SAFETY: plain system color query.
		let highlight = rgb(unsafe { GetSysColor(COLOR_HIGHLIGHT) });
		let pixels = vec![highlight.with_alpha(DEFAULT_ALPHA).premultiply(); (side * side) as usize];
		(side, side, pixels, POINT { x: side / 2, y: side / 2 })
	};
	let Some(bitmap) = dib(width, height, &pixels) else {
		tracing::debug!("cannot create the drag image bitmap");
		return;
	};
	// SAFETY: creates the shell's in-process drag-and-drop helper.
	let helper = unsafe {
		CoCreateInstance::<_, IDragSourceHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER)
	};
	let info = SHDRAGIMAGE {
		sizeDragImage: SIZE { cx: width, cy: height },
		ptOffset:      grab,
		hbmpDragImage: HBITMAP(bitmap),
		crColorKey:    CLR_NONE,
	};
	let attached = helper
		.inspect_err(|e| tracing::debug!(error = %e, "no drag image helper"))
		.is_ok_and(|helper| {
			// SAFETY: on success the helper owns `bitmap` and stores the image on
			// `object`.
			unsafe { helper.InitializeFromBitmap(&info, object) }
				.inspect_err(|e| tracing::debug!(error = %e, "cannot set the drag image"))
				.is_ok()
		});
	if !attached {
		// SAFETY: the bitmap was not handed over.
		unsafe { DeleteObject(bitmap) };
	}
}
