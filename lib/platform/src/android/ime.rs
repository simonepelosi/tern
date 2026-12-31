//! The Java input connection's edits, delivered on the native event loop,
//! the focused field it mirrors, and the window insets the activity pushes
//! for input handling. Keyboard commits and its explicit keys share one
//! queue: Enter must not overtake the text the keyboard just committed.

use std::{
	cell::{Cell, RefCell},
	ffi::c_void,
	path::PathBuf,
	sync::{
		OnceLock,
		atomic::{AtomicBool, AtomicI32, Ordering},
	},
};

use android_activity::{
	AndroidApp, AndroidAppWaker,
	input::{Keycode, MetaState},
};
use jni::{
	Env, EnvUnowned, JavaVM, NativeMethod,
	errors::ThrowRuntimeExAndDefault,
	jni_sig, jni_str,
	objects::{JClass, JObject, JObjectArray, JString, JValue},
	sys::{jboolean, jint, jlong},
};

use super::{field::FieldSync, input::VirtualKey};
use crate::{EditCommand, ShareData, TextField, input::utf16_to_byte};

/// The most Backspace or Delete presses one [`Edit::Delete`] side replays.
const MAX_DELETE: usize = 64;

/// The generation of the activity's edit menu picks: they belong to no
/// input connection.
const MENU: i64 = -1;

/// One editing operation, in the keyboard's order.
pub(super) enum Edit {
	/// Committed text, not synthetic key presses; one line ending in a line
	/// break is that line, then the keyboard's Return, delivered as Enter.
	/// Empty text over a field's selection deletes it.
	Text(String),
	/// Composition and its UTF-8 selection.
	Preedit { text: String, cursor: (usize, usize) },
	/// Backspace (`before`) and Delete (`after`) presses for a deletion
	/// reaching past the input connection's composing buffer, as keys since
	/// terminals need them. The connection converts the input method's
	/// UTF-16 units or code points into characters over the text it
	/// committed itself, and counts one press per unit beyond that. Each side
	/// is clamped to [`MAX_DELETE`], since an input method may ask for any
	/// count up to `Integer.MAX_VALUE`.
	Delete { before: usize, after: usize },
	/// An input connection's context-menu action, or the edit menu's.
	Command(EditCommand),
	/// An explicit IME key (Backspace, Enter, arrows, or a shortcut).
	Key(VirtualKey),
	/// The connection mirroring a field moved its selection to UTF-16
	/// `anchor..focus` of the field it last got, before the text or
	/// composition that replaces it.
	Select { anchor: usize, focus: usize },
}

/// An operation from one particular input connection.
struct Pending {
	generation: i64,
	/// The connection's number for it (0: an edit menu pick).
	seq:        i64,
	edit:       Edit,
}

/// What another app handed this one through an intent.
pub(super) enum Arrival {
	/// A VIEW intent's link.
	Url(String),
	/// An `ACTION_SEND` or `ACTION_SEND_MULTIPLE` intent's text, and its
	/// files as the activity copied them into the cache.
	Share(ShareData),
}

/// Java callbacks can only enqueue work; they never enter the native UI.
/// Arrivals ride the same bridge on their own queue: they belong to no input
/// connection.
struct Bridge {
	sender:   flume::Sender<Pending>,
	arrivals: flume::Sender<Arrival>,
	wake:     AndroidAppWaker,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

/// The software keyboard is visible, as the activity last pushed it.
static KEYBOARD_VISIBLE: AtomicBool = AtomicBool::new(false);

/// The activity heard the system run short of memory
/// (`onTrimMemory`) since the native loop last looked ([`Ime::memory_short`]).
static MEMORY_SHORT: AtomicBool = AtomicBool::new(false);

/// Battery / Battery Saver state last pushed by `StencilActivity` from
/// `ACTION_BATTERY_CHANGED` and `ACTION_POWER_SAVE_MODE_CHANGED`.
static SAVING_POWER: AtomicBool = AtomicBool::new(false);

/// Whether Android is in Battery Saver or running unplugged on battery,
/// pushed on system broadcasts with zero JNI or IPC in the frame path.
pub(crate) fn saving_power() -> bool {
	SAVING_POWER.load(Ordering::Relaxed)
}

/// The system Back gesture's left and right insets in device pixels, as the
/// activity last pushed them (zero with button navigation).
static BACK_INSETS: [AtomicI32; 2] = [AtomicI32::new(0), AtomicI32::new(0)];

/// What the window's foot keeps clear of while the software keyboard slides,
/// in device pixels, as the activity last pushed it; −1 while it rests.
static KEYBOARD_SLIDE: AtomicI32 = AtomicI32::new(-1);

/// [`KEYBOARD_SLIDE`] changed since the native loop last looked
/// ([`keyboard_slid`]).
static KEYBOARD_SLID: AtomicBool = AtomicBool::new(false);

/// Actual software keyboard visibility, not a stale show request after the
/// system hid it.
pub(super) fn keyboard_visible() -> bool {
	KEYBOARD_VISIBLE.load(Ordering::Relaxed)
}

/// What the window's foot keeps clear of while the software keyboard slides
/// in or out, in device pixels; `None` while it rests.
pub(super) fn keyboard_slide() -> Option<i32> {
	Some(KEYBOARD_SLIDE.load(Ordering::Acquire)).filter(|foot| *foot >= 0)
}

/// Whether the keyboard moved or landed since the last call.
pub(super) fn keyboard_slid() -> bool {
	KEYBOARD_SLID.swap(false, Ordering::AcqRel)
}

/// The system Back gesture's `[left, right]` insets in device pixels.
pub(super) fn back_insets() -> [i32; 2] {
	BACK_INSETS
		.each_ref()
		.map(|inset| inset.load(Ordering::Relaxed))
}

/// Runs `f` with the activity on its Java UI thread, after what was queued
/// there before, in its own local reference frame; a failure (a Java
/// exception it caught included) is logged as `what`, the action it could
/// not do.
pub(super) fn on_ui_thread(
	activity: &AndroidApp,
	what: &'static str,
	f: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> jni::errors::Result<()> + Send + 'static,
) {
	let app = activity.clone();
	activity.run_on_java_main_thread(Box::new(move || {
		// SAFETY: the activity's VM lives for the process.
		let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
		let result = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
			// SAFETY: the activity glue owns the global reference; only a
			// borrow is used for this call.
			let activity = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
			f(env, &activity)
		});
		if let Err(error) = result {
			tracing::error!(%error, "cannot {what}");
		}
	}));
}

/// The native side of the activity's text input connection.
pub(super) struct Ime {
	receiver:      flume::Receiver<Pending>,
	/// What the activity's VIEW and SEND intents carried, in delivery order.
	arrivals:      flume::Receiver<Arrival>,
	generation:    Cell<i64>,
	/// The focused input's element id while text input is on.
	input:         Cell<Option<u64>>,
	shown:         Cell<bool>,
	/// The keyboard types each key at once in an input whose app owns its
	/// text ([`Ime::set_raw`]).
	raw:           Cell<bool>,
	/// The focused input takes a secret: the keyboard types a password
	/// ([`Ime::set_secret`]).
	secret:        Cell<bool>,
	/// A new connection is due: `raw` or `secret` changed, or the app
	/// ended the composition itself ([`Ime::restart`]).
	restart:       Cell<bool>,
	/// Whether the native document currently displays a composition.
	pub composing: Cell<bool>,
	/// The focused field and the last edit handled, as Java mirrors them.
	field:         RefCell<FieldSync>,
}

impl Ime {
	/// Registers the native callbacks on the activity subclass loaded by the
	/// APK.
	pub fn new(activity: &AndroidApp) -> jni::errors::Result<Self> {
		let (sender, receiver) = flume::unbounded();
		let (arrival_sender, arrivals) = flume::unbounded();
		// SAFETY: the activity owns the VM for the process's lifetime.
		let vm = unsafe { JavaVM::from_raw(activity.vm_as_ptr().cast()) };
		vm.attach_current_thread(|env| -> jni::errors::Result<()> {
			// SAFETY: the activity glue owns this global reference; this
			// borrow neither deletes it nor escapes the attachment.
			let object = unsafe { JObject::from_raw(env, activity.activity_as_ptr().cast()) };
			let class = env.get_object_class(&object)?;
			// SAFETY: nativeEdit, nativeInsets, nativeKeyboardSlide,
			// nativeOpenUrl, nativeReceived, nativeMemoryShort and
			// nativeSavingPower are static and their Java signatures exactly
			// match native_edit's, native_insets', native_keyboard_slide's,
			// native_open_url's, native_received's, native_memory_short's and
			// native_saving_power's JNI arguments and void returns.
			unsafe {
				env.register_native_methods(class, &[
					NativeMethod::from_raw_parts(
						jni_str!("nativeEdit"),
						jni_str!("(JJILjava/lang/String;II)V"),
						native_edit as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeInsets"),
						jni_str!("(ZII)V"),
						native_insets as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeKeyboardSlide"),
						jni_str!("(I)V"),
						native_keyboard_slide as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeOpenUrl"),
						jni_str!("(Ljava/lang/String;)V"),
						native_open_url as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeReceived"),
						jni_str!("([Ljava/lang/String;Ljava/lang/String;)V"),
						native_received as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeMemoryShort"),
						jni_str!("()V"),
						native_memory_short as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeSavingPower"),
						jni_str!("(Z)V"),
						native_saving_power as *mut c_void,
					),
				])?;
			}
			Ok(())
		})?;
		assert!(
			BRIDGE
				.set(Bridge { sender, arrivals: arrival_sender, wake: activity.create_waker() })
				.is_ok(),
			"only one NativeActivity input connection may run"
		);
		// The launch intent's link and the shares copied so far wait in Java
		// until nativeOpenUrl and nativeReceived exist.
		on_ui_thread(activity, "take Android's opened links and shares", |env, activity| {
			env.call_method(activity, jni_str!("nativeReady"), jni_sig!("()V"), &[])?;
			Ok(())
		});
		Ok(Self {
			receiver,
			arrivals,
			generation: Cell::new(0),
			input: Cell::new(None),
			shown: Cell::new(false),
			raw: Cell::new(false),
			secret: Cell::new(false),
			restart: Cell::new(false),
			composing: Cell::new(false),
			field: RefCell::new(FieldSync::default()),
		})
	}

	/// Keeps focus and keyboard visibility in step without restarting a
	/// composition each frame. `input` is the focused input's element id
	/// while text input is on: turning input on or off, or moving focus to
	/// another input, starts a new connection, so a composition never
	/// commits into a field other than its own. A tap forces another show
	/// request after the user dismissed the keyboard with Back. Raw keys
	/// turning on or off ([`Ime::set_raw`]), a secret input's
	/// ([`Ime::set_secret`]) and [`Ime::restart`] start a new connection too.
	/// Returns a canceled composition.
	pub fn sync(
		&self,
		activity: &AndroidApp,
		input: Option<u64>,
		shown: bool,
		tapped: bool,
	) -> bool {
		let restart = (self.input.replace(input) != input) | self.restart.replace(false);
		let visibility = self.shown.replace(shown) != shown;
		if !restart && !visibility && !tapped {
			return false;
		}
		if restart {
			self
				.generation
				.update(|generation| generation.wrapping_add(1));
			self.field.borrow_mut().restart(self.generation.get());
		}
		// The old connection's own cancel arrives under its stale generation.
		let canceled = restart && self.composing.replace(false);
		self.post(activity, Some((input.is_some(), shown)));
		canceled
	}

	/// Whether the keyboard types each key at once where the app owns the
	/// text (the focused input takes no input method): returns whether that
	/// changed, which the next [`Ime::sync`] turns into a new connection.
	pub fn set_raw(&self, raw: bool) -> bool {
		let changed = self.raw.replace(raw) != raw;
		if changed {
			self.restart.set(true);
		}
		changed
	}

	/// Whether the focused input takes a secret (a password input type, no
	/// suggestions); a change becomes a new connection on the next
	/// [`Ime::sync`].
	pub fn set_secret(&self, secret: bool) {
		if self.secret.replace(secret) != secret {
			self.restart.set(true);
		}
	}

	/// Starts a new connection on the next [`Ime::sync`]: the old one's
	/// composition goes nowhere, and the keyboard composes afresh (the app
	/// committed the composition itself).
	pub fn restart(&self) {
		self.restart.set(true);
	}

	/// The focused input's field (`None`: the keyboard reads no text there)
	/// and whether it takes prose, which [`Ime::push_field`] sends to Java;
	/// returns whether the field, its text or its selection changed.
	pub fn set_field(&self, field: Option<&TextField>, autocorrect: bool) -> bool {
		self.field.borrow_mut().set_field(field, autocorrect)
	}

	/// Sends Java the field and the last edit handled, when either changed
	/// since it last heard.
	pub fn push_field(&self, activity: &AndroidApp) {
		self.post(activity, None);
	}

	/// The field's byte range of an [`Edit::Select`], `None` without a
	/// field.
	pub fn select(&self, anchor: usize, focus: usize) -> Option<(usize, usize)> {
		self.field.borrow().select(anchor, focus)
	}

	/// The field has a non-empty selection.
	pub fn selected(&self) -> bool {
		self.field.borrow().selected()
	}

	/// Sends Java what changed of the field (first, so a restarted
	/// connection starts from it) and, with `keyboard`, the connection's
	/// `(enabled, shown)` state.
	fn post(&self, activity: &AndroidApp, keyboard: Option<(bool, bool)>) {
		let report = self.field.borrow_mut().report();
		if report.is_none() && keyboard.is_none() {
			return;
		}
		let generation = self.generation.get();
		let raw = self.raw.get();
		let secret = self.secret.get();
		on_ui_thread(activity, "update Android text input", move |env, activity| {
			if let Some(report) = report {
				let (text, anchor, focus): (JObject<'_>, _, _) = match report.field {
					Some(field) => (env.new_string(&field.text)?.into(), field.anchor, field.focus),
					None => (JObject::null(), 0, 0),
				};
				let offset = |at: usize| i32::try_from(at).unwrap_or(i32::MAX);
				env.call_method(
					activity,
					jni_str!("setTextField"),
					jni_sig!("(JJLjava/lang/String;IIZZ)V"),
					&[
						JValue::Long(report.generation),
						JValue::Long(report.ack),
						JValue::Object(&text),
						JValue::Int(offset(anchor)),
						JValue::Int(offset(focus)),
						JValue::Bool(report.autocorrect),
						JValue::Bool(report.live),
					],
				)?;
			}
			if let Some((enabled, shown)) = keyboard {
				env.call_method(activity, jni_str!("setTextInput"), jni_sig!("(JZZZZ)V"), &[
					JValue::Long(generation),
					JValue::Bool(enabled),
					JValue::Bool(shown),
					JValue::Bool(raw),
					JValue::Bool(secret),
				])?;
			}
			Ok(())
		});
	}

	/// The next link a VIEW intent opened or images a SEND intent shared.
	pub fn next_arrival(&self) -> Option<Arrival> {
		self.arrivals.try_recv().ok()
	}

	/// Whether the system ran short of memory (`onTrimMemory`) since the
	/// last call.
	pub fn memory_short(&self) -> bool {
		MEMORY_SHORT.swap(false, Ordering::Relaxed)
	}

	/// The next edit to handle, counted as handled for the reports that
	/// follow. Discards callbacks from connections invalidated by blur or
	/// suspend; edit menu picks pass.
	pub fn next(&self) -> Option<Edit> {
		while let Ok(pending) = self.receiver.try_recv() {
			if pending.generation == MENU {
				return Some(pending.edit);
			}
			if self.input.get().is_some() && pending.generation == self.generation.get() {
				self.field.borrow_mut().handling(pending.seq);
				return Some(pending.edit);
			}
		}
		None
	}
}

/// Called only by `StencilActivity.nativeEdit`. `EnvUnowned` catches Rust
/// panics before they could unwind through the JVM.
extern "system" fn native_edit<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	generation: jlong,
	seq: jlong,
	kind: jint,
	text: JString<'local>,
	start: jint,
	end: jint,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let Some(bridge) = BRIDGE.get() else {
			return Ok(());
		};
		let count = |n: jint| usize::try_from(n).unwrap_or_default();
		let edit = match kind {
			0 => Edit::Text(text.mutf8_chars(env)?.to_str().into_owned()),
			1 => {
				let text = text.mutf8_chars(env)?.to_str().into_owned();
				let cursor = (utf16_to_byte(&text, count(start)), utf16_to_byte(&text, count(end)));
				Edit::Preedit { text, cursor }
			},
			2 => Edit::Delete {
				before: count(start).min(MAX_DELETE),
				after:  count(end).min(MAX_DELETE),
			},
			3 => Edit::Command(match start {
				16908319 => EditCommand::SelectAll,
				16908320 => EditCommand::Cut,
				16908321 => EditCommand::Copy,
				16908322 => EditCommand::Paste,
				_ => return Ok(()),
			}),
			4..=6 => Edit::Key(VirtualKey {
				code:   Keycode::from(start as u32),
				meta:   MetaState(end as u32),
				typed:  text.mutf8_chars(env)?.to_str().chars().next(),
				down:   kind != 5,
				repeat: kind == 6,
			}),
			7 => Edit::Select { anchor: count(start), focus: count(end) },
			_ => return Ok(()),
		};
		if bridge
			.sender
			.send(Pending { generation, seq, edit })
			.is_ok()
		{
			bridge.wake.wake();
		}
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}

/// Called only by StencilActivity.nativeOpenUrl on its UI thread, once per
/// VIEW intent delivery (the launch intent's or `onNewIntent`'s).
extern "system" fn native_open_url<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	url: JString<'local>,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let Some(bridge) = BRIDGE.get() else {
			return Ok(());
		};
		let url = url.mutf8_chars(env)?.to_str().into_owned();
		if bridge.arrivals.send(Arrival::Url(url)).is_ok() {
			bridge.wake.wake();
		}
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}

/// Called only by StencilActivity.nativeReceived on its UI thread, once per
/// `ACTION_SEND` or `ACTION_SEND_MULTIPLE` delivery that holds text or any
/// of whose files it copied: the files' absolute paths, in the sender's
/// order, and the text (null: none).
extern "system" fn native_received<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	paths: JObjectArray<'local, JString<'local>>,
	text: JString<'local>,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let Some(bridge) = BRIDGE.get() else {
			return Ok(());
		};
		let count = paths.len(env)?;
		let mut files = Vec::with_capacity(count);
		for at in 0..count {
			let path = paths.get_element(env, at)?;
			files.push(PathBuf::from(path.mutf8_chars(env)?.to_str().into_owned()));
		}
		let text = if text.is_null() {
			None
		} else {
			Some(text.mutf8_chars(env)?.to_str().into_owned())
		};
		tracing::debug!(files = files.len(), text = text.is_some(), "share received");
		let share = ShareData { text, files, ..ShareData::default() };
		if bridge.arrivals.send(Arrival::Share(share)).is_ok() {
			bridge.wake.wake();
		}
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}

/// Called only by StencilActivity.nativeMemoryShort on its UI thread, from
/// `onTrimMemory` while the system runs low on memory or keeps the app in
/// the background: the native loop wakes to let go of what it can.
extern "system" fn native_memory_short<'local>(_env: EnvUnowned<'local>, _class: JClass<'local>) {
	MEMORY_SHORT.store(true, Ordering::Relaxed);
	if let Some(bridge) = BRIDGE.get() {
		bridge.wake.wake();
	}
}

/// Called only by `StencilActivity.nativeSavingPower` on its UI thread when
/// Battery Saver or charger state changes.
extern "system" fn native_saving_power<'local>(
	_env: EnvUnowned<'local>,
	_class: JClass<'local>,
	saving: jboolean,
) {
	if SAVING_POWER.swap(saving, Ordering::Relaxed) != saving {
		tracing::debug!(saving, "power saving");
	}
}

/// Called only by StencilActivity.nativeInsets on its UI thread, whenever
/// keyboard visibility or the Back gesture insets change.
extern "system" fn native_insets<'local>(
	_env: EnvUnowned<'local>,
	_class: JClass<'local>,
	keyboard: jboolean,
	left: jint,
	right: jint,
) {
	BACK_INSETS[0].store(left, Ordering::Relaxed);
	BACK_INSETS[1].store(right, Ordering::Relaxed);
	if KEYBOARD_VISIBLE.swap(keyboard, Ordering::Relaxed) != keyboard
		&& let Some(bridge) = BRIDGE.get()
	{
		bridge.wake.wake();
	}
}

/// Called only by StencilActivity.nativeKeyboardSlide on its UI thread, once
/// per display frame while the software keyboard slides and once it lands.
extern "system" fn native_keyboard_slide<'local>(
	_env: EnvUnowned<'local>,
	_class: JClass<'local>,
	foot: jint,
) {
	if KEYBOARD_SLIDE.swap(foot, Ordering::AcqRel) != foot
		&& let Some(bridge) = BRIDGE.get()
	{
		KEYBOARD_SLID.store(true, Ordering::Release);
		bridge.wake.wake();
	}
}
