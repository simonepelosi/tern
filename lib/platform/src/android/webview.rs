//! Android's `WebView`s live on the activity's Java UI thread. Only the native
//! loop talks to the app. It keeps the placement of each page for input:
//! `NativeActivity` gets first refusal, before Android dispatches to Views.

use std::{ffi::c_void, sync::OnceLock};

use android_activity::{
	AndroidApp, AndroidAppWaker,
	input::{Keycode, MetaState, MotionAction, MotionEvent},
};
use jni::{
	Env, EnvUnowned, JavaVM, NativeMethod,
	errors::ThrowRuntimeExAndDefault,
	jni_sig, jni_str,
	objects::{JByteBuffer, JClass, JFloatArray, JLongArray, JObject, JString, JValue},
	sys::{jdouble, jint, jlong},
};
use parking_lot::Mutex;
use stencil_math::DCorners;

use super::{State, ime::on_ui_thread};
use crate::{Event, Rect, Vec2, WebNav, WebViewEvent, WebViewId, WebViewLook, WebViewSnapshot};

struct Bridge {
	events: flume::Sender<(WebViewId, WebViewEvent)>,
	wake:   AndroidAppWaker,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

fn report(id: jlong, event: WebViewEvent) {
	if let Some(bridge) = BRIDGE.get()
		&& bridge.events.send((WebViewId(id as u64), event)).is_ok()
	{
		bridge.wake.wake();
	}
}

/// Runs `f` on the UI thread with the activity's `WebViews` instance.
fn call_views(
	state: &State,
	what: &'static str,
	f: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> jni::errors::Result<()> + Send + 'static,
) {
	on_ui_thread(&state.activity, what, move |env, activity| {
		let views = env
			.get_field(activity, jni_str!("webViews"), jni_sig!("Lso/stencil/platform/WebViews;"))?
			.l()?;
		f(env, &views)
	});
}

fn store_name(store: crate::WebStore<'_>) -> Option<String> {
	match store {
		crate::WebStore::Named(name) => Some(name.to_owned()),
		crate::WebStore::Default | crate::WebStore::Private => None,
	}
}

/// `StencilActivity.nativeWebEvent`. The kinds are `WebViews`' event codes.
extern "system" fn native_event<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	id: jlong,
	kind: jint,
	value: JString<'local>,
	a: jdouble,
	b: jdouble,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let text = || value.mutf8_chars(env).map(|s| s.to_str().into_owned());
		let event = match kind {
			0 => WebViewEvent::Title(text()?),
			1 => WebViewEvent::Url(text()?),
			2 => WebViewEvent::Progress(a),
			3 => WebViewEvent::Failed(if !value.is_null() {
				text()?
			} else if a == 2.0 {
				stencil_i18n::tr!("system.unsupported").into_owned()
			} else if a != 0.0 {
				stencil_i18n::tr!("web_error.no_engine").into_owned()
			} else {
				stencil_i18n::tr!("webview.unshown").into_owned()
			}),
			4 => WebViewEvent::Gone(if a == 0.0 {
				stencil_i18n::tr!("web_error.page_gone").into_owned()
			} else {
				stencil_i18n::tr!("webview.crashed").into_owned()
			}),
			5 => WebViewEvent::History { back: a != 0.0, forward: b != 0.0 },
			6 => WebViewEvent::Focus(a != 0.0),
			7 => WebViewEvent::Painted,
			8 => WebViewEvent::Scrolled { y: a, down: b != 0.0 },
			9 => {
				let mut shots = SNAPSHOTS.lock();
				let shot = shots
					.iter()
					.position(|(page, _)| *page == id)
					.map(|i| shots.swap_remove(i).1);
				match shot {
					_ if a < 0.0 => return Ok(()), // Closed during capture.
					Some(shot) if a > 0.0 => WebViewEvent::Snapshot(shot),
					_ => WebViewEvent::SnapshotFailed,
				}
			},
			10 => WebViewEvent::PointerFocus,
			_ => return Ok(()),
		};
		report(id, event);
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}

/// The worker stages at most one still per page until the UI thread confirms
/// the same renderer is live. Never hold the lock during readback.
static SNAPSHOTS: Mutex<Vec<(jlong, WebViewSnapshot)>> = Mutex::new(Vec::new());

/// `StencilActivity.nativeWebSnapshot`: copy the hardware surface's
/// premultiplied RGBA rows directly from the image plane, skipping padding.
extern "system" fn native_snapshot<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	id: jlong,
	width: jint,
	height: jint,
	stride: jint,
	pixels: JByteBuffer<'local>,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let (Ok(data), Ok(capacity)) =
			(env.get_direct_buffer_address(&pixels), env.get_direct_buffer_capacity(&pixels))
		else {
			return Ok(());
		};
		// The last row's trailing padding need not be mapped.
		if width <= 0
			|| height <= 0
			|| stride / 4 < width
			|| i64::from(height - 1) * i64::from(stride) + i64::from(width) * 4 > capacity as i64
		{
			return Ok(());
		}
		let (row, rows, stride) = (width as usize * 4, height as usize, stride as usize);
		let mut rgba = Vec::new();
		if rgba.try_reserve_exact(row * rows).is_err() {
			return Ok(());
		}
		for y in 0..rows {
			// SAFETY: Java holds the acquired Image open and immutable across
			// this call. Each row fits the direct buffer checked above.
			let bytes = unsafe { std::slice::from_raw_parts(data.add(y * stride), row) };
			rgba.extend_from_slice(bytes);
		}
		let shot = WebViewSnapshot { width: width as u32, height: height as u32, rgba };
		SNAPSHOTS.lock().push((id, shot));
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>();
}

pub(super) struct Views {
	events: flume::Receiver<(WebViewId, WebViewEvent)>,
	pages:  Vec<Page>,
	/// A stream stays with the recipient of Down, even outside its bounds.
	touch:  bool,
	focus:  Option<WebViewId>,
}

struct Page {
	id:      WebViewId,
	rect:    Rect,
	look:    WebViewLook,
	visible: bool,
}

impl Views {
	pub fn new(activity: &AndroidApp) -> jni::errors::Result<Self> {
		let (events, receiver) = flume::unbounded();
		// SAFETY: the activity's VM lives for the process.
		let vm = unsafe { JavaVM::from_raw(activity.vm_as_ptr().cast()) };
		vm.attach_current_thread(|env| -> jni::errors::Result<()> {
			// SAFETY: the activity owns this global reference for the attachment.
			let object = unsafe { JObject::from_raw(env, activity.activity_as_ptr().cast()) };
			let class = env.get_object_class(&object)?;
			// SAFETY: both callbacks match the static methods on StencilActivity,
			// including their JNI argument types and void return.
			unsafe {
				env.register_native_methods(class, &[
					NativeMethod::from_raw_parts(
						jni_str!("nativeWebEvent"),
						jni_str!("(JILjava/lang/String;DD)V"),
						native_event as *mut c_void,
					),
					NativeMethod::from_raw_parts(
						jni_str!("nativeWebSnapshot"),
						jni_str!("(JIIILjava/nio/ByteBuffer;)V"),
						native_snapshot as *mut c_void,
					),
				])?;
			}
			Ok(())
		})?;
		assert!(
			BRIDGE
				.set(Bridge { events, wake: activity.create_waker() })
				.is_ok()
		);
		Ok(Self { events: receiver, pages: Vec::new(), touch: false, focus: None })
	}

	pub fn next(&mut self) -> Option<Event> {
		while let Ok((id, event)) = self.events.try_recv() {
			let Some(page) = self.pages.iter().find(|p| p.id == id) else {
				continue;
			};
			match event {
				WebViewEvent::Focus(true) | WebViewEvent::PointerFocus if page.visible => {
					self.focus = Some(id);
				},
				WebViewEvent::Focus(false) | WebViewEvent::Gone(_) if self.focus == Some(id) => {
					self.focus = None;
				},
				_ => {},
			}
			return Some(Event::WebView { id, event });
		}
		None
	}

	pub fn create(
		&mut self,
		state: &State,
		url: &str,
		rect: Rect,
		store: crate::WebStore<'_>,
	) -> WebViewId {
		let id = WebViewId::next();
		let page = Page { id, rect, look: WebViewLook::default(), visible: false };
		let url = url.to_owned();
		let private = store == crate::WebStore::Private;
		let name = store_name(store);
		call_views(state, "create the web view", move |env, views| {
			let url = env.new_string(url)?;
			let name = match name {
				Some(name) => env.new_string(name)?,
				None => JString::null(),
			};
			env.call_method(
				views,
				jni_str!("create"),
				jni_sig!("(JLjava/lang/String;Ljava/lang/String;Z)V"),
				&[
					JValue::Long(id.0 as jlong),
					JValue::Object(&url),
					JValue::Object(&name),
					JValue::Bool(private),
				],
			)?;
			Ok(())
		});
		page.place(state, true);
		self.pages.push(page);
		id
	}

	pub fn place(&mut self, state: &State, id: WebViewId, rect: Rect, look: Option<&WebViewLook>) {
		if let Some(page) = self.pages.iter_mut().find(|p| p.id == id) {
			page.rect = rect;
			if let Some(look) = look {
				page.look.clone_from(look);
			}
			page.place(state, look.is_some());
		}
	}

	/// Insets and density can change without a change to any CSS rectangle.
	pub fn reposition(&self, state: &State) {
		for page in &self.pages {
			page.place(state, true);
		}
	}

	pub fn visible(&mut self, state: &State, id: WebViewId, on: bool) {
		if let Some(page) = self.pages.iter_mut().find(|p| p.id == id) {
			page.visible = on;
		}
		if !on && self.focus == Some(id) {
			self.focus = None;
		}
		call_views(state, "set web view visibility", move |env, views| {
			env.call_method(views, jni_str!("visible"), jni_sig!("(JZ)V"), &[
				JValue::Long(id.0 as jlong),
				JValue::Bool(on),
			])?;
			Ok(())
		});
	}

	pub fn navigate(state: &State, id: WebViewId, url: &str) {
		let url = url.to_owned();
		call_views(state, "load the web page", move |env, views| {
			let url = env.new_string(url)?;
			env.call_method(views, jni_str!("navigate"), jni_sig!("(JLjava/lang/String;)V"), &[
				JValue::Long(id.0 as jlong),
				JValue::Object(&url),
			])?;
			Ok(())
		});
	}

	pub fn go(state: &State, id: WebViewId, nav: WebNav) {
		let cmd = match nav {
			WebNav::Back => 0,
			WebNav::Forward => 1,
			WebNav::Reload => 2,
			WebNav::Stop => 3,
		};
		call_views(state, "navigate the web view", move |env, views| {
			env.call_method(views, jni_str!("go"), jni_sig!("(JI)V"), &[
				JValue::Long(id.0 as jlong),
				JValue::Int(cmd),
			])?;
			Ok(())
		});
	}

	pub fn focus(state: &State, id: WebViewId, on: bool) {
		call_views(state, "focus the web view", move |env, views| {
			env.call_method(views, jni_str!("focus"), jni_sig!("(JZ)V"), &[
				JValue::Long(id.0 as jlong),
				JValue::Bool(on),
			])?;
			Ok(())
		});
	}

	pub fn destroy(&mut self, state: &State, id: WebViewId) {
		self.pages.retain(|p| p.id != id);
		if self.focus == Some(id) {
			self.focus = None;
		}
		call_views(state, "remove the web view", move |env, views| {
			env.call_method(views, jni_str!("destroy"), jni_sig!("(J)V"), &[JValue::Long(
				id.0 as jlong,
			)])?;
			Ok(())
		});
	}

	pub fn order(state: &State, order: &[WebViewId]) {
		if order.len() < 2 {
			return;
		}
		let ids: Vec<_> = order.iter().map(|id| id.0 as jlong).collect();
		call_views(state, "stack the web views", move |env, views| {
			let order = JLongArray::new(env, ids.len())?;
			order.set_region(env, 0, &ids)?;
			env.call_method(views, jni_str!("order"), jni_sig!("([J)V"), &[JValue::Object(&order)])?;
			Ok(())
		});
	}

	pub fn snapshot(state: &State, id: WebViewId) {
		call_views(state, "capture the web view", move |env, views| {
			env.call_method(views, jni_str!("snapshot"), jni_sig!("(J)V"), &[JValue::Long(
				id.0 as jlong,
			)])?;
			Ok(())
		});
	}

	pub fn clear_data(state: &State, store: crate::WebStore<'_>) {
		let name = store_name(store);
		call_views(state, "clear website data", move |env, views| {
			let name = match name {
				Some(name) => env.new_string(name)?,
				None => JString::null(),
			};
			env.call_method(views, jni_str!("clearData"), jni_sig!("(Ljava/lang/String;)V"), &[
				JValue::Object(&name),
			])?;
			Ok(())
		});
	}

	/// A transcript can take plain Escape back from its embedded page.
	/// Back always follows Tern's normal Android back handling.
	pub fn takes_key(&self, code: Keycode, meta: MetaState) -> bool {
		let Some(id) = self.focus else { return false };
		match code {
			Keycode::Back => false,
			Keycode::Escape if super::input::modifiers(meta) == crate::Modifiers::default() => !self
				.pages
				.iter()
				.any(|page| page.id == id && page.look.escapes),
			_ => true,
		}
	}

	/// An unhandled native event continues to Android's View hierarchy.
	pub fn takes_motion(&mut self, state: &State, motion: &MotionEvent<'_>) -> bool {
		let action = motion.action();
		match action {
			MotionAction::Move | MotionAction::PointerDown | MotionAction::PointerUp => {
				return self.touch;
			},
			MotionAction::Up | MotionAction::Cancel => return std::mem::take(&mut self.touch),
			_ => {},
		}
		if self.pages.is_empty() {
			return false;
		}
		let pointer = motion.pointer_at_index(motion.pointer_index());
		let point = state.point(pointer.x(), pointer.y()).as_vec2();
		let hit = self
			.pages
			.iter()
			.any(|p| p.hit(point, action == MotionAction::Scroll));
		if action == MotionAction::Down {
			self.touch = hit;
		}
		hit
	}
}

impl Page {
	fn hit(&self, point: Vec2, wheel: bool) -> bool {
		let look = &self.look;
		self.visible
			&& look.alpha > 0.0
			&& !look.offstage
			&& (look.interactive || (wheel && look.wheel))
			&& look.clip.is_none_or(|clip| clip.contains(point))
			&& rounded(self.rect, look.radius, look.zoom, point)
			&& !look
				.holes
				.iter()
				.any(|hole| rounded(hole.rect, hole.radius, 1.0, point))
	}

	fn place(&self, state: &State, restyle: bool) {
		let id = self.id.0 as jlong;
		let [x, y, right, bottom] = bounds(state, self.rect).map(|v| v.round() as i32);
		let style = restyle.then(|| style(state, &self.look));
		call_views(state, "place the web view", move |env, views| {
			let array = if let Some(style) = style {
				let array = JFloatArray::new(env, style.len())?;
				array.set_region(env, 0, &style)?;
				array
			} else {
				JFloatArray::null()
			};
			env.call_method(views, jni_str!("place"), jni_sig!("(JIIII[F)V"), &[
				JValue::Long(id),
				JValue::Int(x),
				JValue::Int(y),
				JValue::Int(right.saturating_sub(x)),
				JValue::Int(bottom.saturating_sub(y)),
				JValue::Object(&array),
			])?;
			Ok(())
		});
	}
}

fn bounds(state: &State, rect: Rect) -> [f32; 4] {
	let min = state.window_px(rect.x, rect.y);
	let max = state.window_px(rect.right(), rect.bottom());
	[min.x, min.y, max.x, max.y]
}

/// `WebLayer`'s style in surface pixels. A move alone reuses the previous
/// style.
fn style(state: &State, look: &WebViewLook) -> Vec<f32> {
	let scale = state.scale.get();
	// Only page zoom reflows Chromium. The snapped destination edges can
	// move a pixel apart during a translation, even at constant zoom.
	let viewport = |local: f32| (f64::from(local) * scale / look.page_zoom).round() as f32;
	let mut data = Vec::with_capacity(14 + 8 * look.holes.len());
	data.extend([
		if look.offstage {
			0.0
		} else {
			look.alpha as f32
		},
		f32::from(look.interactive),
		f32::from(look.wheel),
		f32::from(look.scrollbars),
		viewport(look.size.w),
		viewport(look.size.h),
	]);
	data.extend(
		look
			.radius
			.to_array()
			.map(|r| (r * scale * look.zoom) as f32),
	);
	data.extend(
		look
			.clip
			.map_or([-f32::MAX, -f32::MAX, f32::MAX, f32::MAX], |r| bounds(state, r)),
	);
	for hole in &look.holes {
		data.extend(bounds(state, hole.rect));
		data.extend(hole.radius.to_array().map(|r| (r * scale) as f32));
	}
	data
}

fn rounded(rect: Rect, radius: DCorners, zoom: f64, p: Vec2) -> bool {
	if !rect.contains(p) {
		return false;
	}
	let (left, top, right, bottom) =
		(p.x - rect.x, p.y - rect.y, rect.right() - p.x, rect.bottom() - p.y);
	let inside = |x: f32, y: f32, r: f64| {
		let r = (r * zoom) as f32;
		x >= r || y >= r || (r - x).powi(2) + (r - y).powi(2) <= r * r
	};
	inside(left, top, radius.top_left)
		&& inside(right, top, radius.top_right)
		&& inside(right, bottom, radius.bottom_right)
		&& inside(left, bottom, radius.bottom_left)
}
