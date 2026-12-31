//! The UIKit application: [`run`] hands the app to `UIApplicationMain`; the
//! scene delegate opens the one window when its scene connects, with a
//! [`StencilViewController`] whose root view lays the app's
//! [`StencilView`] out inside the safe area and above the software
//! keyboard. Launches forwarded by [`single_instance`](crate::single_instance)
//! and URLs the system opens the app with reach the view as events, as do
//! images shared to the app through its share extension (`inbox`: as the
//! scene becomes active or opens a URL, before that URL), the device's push
//! token and taps on notifications; a pushed `clear`
//! withdraws its notification here (`push`), and leaving the screen may
//! begin a background task (`grace`).
//!
//! The system also launches the app in the background without connecting a
//! scene, for a button on a Live Activity or the token of one a push started
//! (`live`). The app then starts without a window (`deliver_or_start`), and
//! gets one when the user opens it and a scene connects.

use std::{
	cell::{Cell, RefCell},
	ffi::CStr,
};

#[cfg(feature = "notifications")]
use block2::DynBlock;
use dispatch2::DispatchQueue;
use objc2::{
	ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
	rc::Retained,
	runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol},
	sel,
};
use objc2_core_foundation::{CGFloat, CGRect};
#[cfg(feature = "notifications")]
use objc2_foundation::NSData;
#[cfg(feature = "notifications")]
use objc2_foundation::NSError;
use objc2_foundation::{
	NSDictionary, NSNotification, NSNotificationCenter, NSSet, NSString, NSURL,
};

#[cfg(feature = "notifications")]
use super::live;
#[cfg(feature = "notifications")]
use super::notify;
#[cfg(feature = "notifications")]
use super::push;
use super::{
	grace,
	host::Host,
	inbox,
	uikit::{
		self, UIApplicationDelegate, UIApplicationMain, UIKeyboardFrameEndUserInfoKey,
		UIKeyboardWillChangeFrameNotification, UIResponder, UIScene, UISceneDelegate, UIScreen,
		UIView, UIViewController, UIWindow, UIWindowScene, UIWindowSceneDelegate,
	},
	view::StencilView,
};
use crate::{App, AppPhase, Event, PowerEvent, WindowOptions, instance};

thread_local! {
	/// The first window's options and app, until the app starts.
	static PENDING: RefCell<Option<(WindowOptions, Box<dyn App>)>> = const { RefCell::new(None) };
	/// The controller of the app's view, once the app started.
	static CONTROLLER: RefCell<Option<Retained<StencilViewController>>> =
		const { RefCell::new(None) };
	/// The window, once its scene connected.
	static WINDOW: RefCell<Option<Retained<UIWindow>>> = const { RefCell::new(None) };
	/// Events that arrived before the view did.
	static EARLY: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

/// Runs the UIKit application with `app` in its window; never returns.
pub fn run(options: WindowOptions, app: Box<dyn App>) -> ! {
	let _ =
		MainThreadMarker::new().expect("stencil_platform::run must be called on the main thread");
	tracing::info!("app launched");
	PENDING.with_borrow_mut(|pending| *pending = Some((options, app)));
	instance::set_waker(|| DispatchQueue::main().exec_async(forward_launches));
	// The scene delegate's class must exist before UIKit looks it up.
	let _ = SceneDelegate::class();
	let delegate = NSString::from_str(&class_name(AppDelegate::class()));
	// SAFETY: called once on the main thread; UIKit ignores the (empty)
	// arguments, which the app already read from the process.
	unsafe { UIApplicationMain(0, std::ptr::null_mut(), None, Some(&delegate)) };
	std::process::exit(0)
}

/// The Objective-C name of `class`.
fn class_name(class: &AnyClass) -> String {
	let name: &CStr = class.name();
	name.to_string_lossy().into_owned()
}

/// The app's view, once the app started.
fn view() -> Option<Retained<StencilView>> {
	CONTROLLER.with_borrow(|slot| slot.as_ref().map(|controller| controller.stencil()))
}

/// Delivers `event` to the app, or keeps it until the view exists.
pub(super) fn deliver(event: Event) {
	match view() {
		Some(view) if view.is_attached() => {
			view.dispatch(event);
		},
		_ => EARLY.with_borrow_mut(|early| early.push(event)),
	}
}

/// Delivers `event` like [`deliver`], first starting the app without a
/// window when the system launched it in the background and connected no
/// scene: none connects before the user opens the app, and `event` cannot
/// wait for that. The app first hears that it is in the background, as a
/// scene entering it would tell.
#[cfg(feature = "notifications")]
pub(super) fn deliver_or_start(mtm: MainThreadMarker, event: Event) {
	// SAFETY: `applicationState` takes nothing and returns the app's
	// `UIApplicationState` (an `NSInteger`).
	let state: isize = unsafe { msg_send![&*uikit::application(), applicationState] };
	if state == uikit::APPLICATION_STATE_BACKGROUND
		&& let Some((controller, app)) = prepare(mtm)
	{
		tracing::info!("app started without a window");
		controller.stencil().set_backgrounded(true);
		EARLY.with_borrow_mut(|early| early.insert(0, Event::AppPhase(AppPhase::Background)));
		attach(controller, app);
	}
	deliver(event);
}

/// Delivers the launches forwarded by later instances.
fn forward_launches() {
	for launch in instance::take()
		.into_iter()
		.filter_map(instance::Pending::accept)
	{
		deliver(Event::SecondInstance { args: launch.args, cwd: launch.cwd });
	}
}

/// Delivers each share the share extension left in the inbox as an
/// [`Event::Received`].
fn receive_shares() {
	for share in inbox::drain() {
		deliver(Event::Received(share));
	}
}

/// Delivers the URLs of a set of `UIOpenURLContext`s: file URLs as one
/// [`Event::OpenFiles`], each other one as an [`Event::OpenUrl`]. The shares
/// in the inbox go first: the share extension opens the app with a URL once
/// it wrote one.
fn open_url_contexts(contexts: &NSSet<AnyObject>) {
	receive_shares();
	let mut files = Vec::new();
	for context in contexts.iter() {
		// SAFETY: `URL` takes nothing and returns the context's `NSURL`.
		let url: Retained<NSURL> = unsafe { msg_send![&*context, URL] };
		if url.isFileURL() {
			files.extend(url.to_file_path());
		} else if let Some(text) = url.absoluteString() {
			deliver(Event::OpenUrl(text.to_string()));
		}
	}
	if !files.is_empty() {
		deliver(Event::OpenFiles(files));
	}
}

define_class!(
	// SAFETY:
	// - UIResponder may be subclassed; it is main-thread-only.
	// - `AppDelegate` has no ivars and does not implement `Drop`.
	#[unsafe(super(UIResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[name = "StencilAppDelegate"]
	struct AppDelegate;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for AppDelegate {}

	// SAFETY: the signatures match `UIApplicationDelegate`.
	unsafe impl UIApplicationDelegate for AppDelegate {
		#[unsafe(method(application:didFinishLaunchingWithOptions:))]
		fn did_finish_launching(&self, _app: &AnyObject, _options: Option<&AnyObject>) -> bool {
			// A tap on a notification may be what launched the app: the
			// system hands it only to a delegate installed by now.
			#[cfg(feature = "notifications")]
			notify::launched();
			// So may a button on a Live Activity: its answer goes to the
			// handler installed by now.
			#[cfg(feature = "notifications")]
			live::launched();
			true
		}

		/// APNs registered the device ([`Host::register_push`]) or replaced
		/// its token.
		#[cfg(feature = "notifications")]
		#[unsafe(method(application:didRegisterForRemoteNotificationsWithDeviceToken:))]
		fn did_register_push(&self, _app: &AnyObject, token: &NSData) {
			tracing::debug!("registered for remote notifications");
			deliver(Event::PushToken(Ok(push::token(token))));
		}

		/// The device has no token: no network path to APNs, or a build
		/// without the `aps-environment` entitlement.
		#[cfg(feature = "notifications")]
		#[unsafe(method(application:didFailToRegisterForRemoteNotificationsWithError:))]
		fn did_fail_push(&self, _app: &AnyObject, error: &NSError) {
			let reason = error.localizedDescription().to_string();
			tracing::warn!(error = %reason, "cannot register for remote notifications");
			deliver(Event::PushToken(Err(reason)));
		}

		/// A background push arrived (the `remote-notification` background
		/// mode): the app runs until `done` is called.
		#[cfg(feature = "notifications")]
		#[unsafe(method(application:didReceiveRemoteNotification:fetchCompletionHandler:))]
		fn did_receive_push(
			&self,
			_app: &AnyObject,
			info: &NSDictionary,
			done: &DynBlock<dyn Fn(usize)>,
		) {
			push::received(self.mtm(), info, done);
		}

		#[unsafe(method_id(application:configurationForConnectingSceneSession:options:))]
		fn configuration(
			&self,
			_app: &AnyObject,
			session: &AnyObject,
			_options: &AnyObject,
		) -> Retained<AnyObject> {
			let class = AnyClass::get(c"UISceneConfiguration").expect("UIKit defines scenes");
			// SAFETY: `role` returns the session's role string;
			// `configurationWithName:sessionRole:` takes a name and that role;
			// `setDelegateClass:` takes a class conforming to UISceneDelegate.
			unsafe {
				let role: Retained<NSString> = msg_send![session, role];
				let name = NSString::from_str("Default");
				let configuration: Retained<AnyObject> =
					msg_send![class, configurationWithName: &*name, sessionRole: &*role];
				let _: () = msg_send![&*configuration, setDelegateClass: SceneDelegate::class()];
				configuration
			}
		}

		#[unsafe(method(applicationWillTerminate:))]
		fn will_terminate(&self, _app: &AnyObject) {
			tracing::debug!("app terminating");
			if let Some(view) = view() {
				view.detach();
			}
		}

		/// Ends the app unless it lets go of memory: the app drops what it
		/// can make again ([`PowerEvent::LowMemory`]). One before the app
		/// runs finds nothing to drop.
		#[unsafe(method(applicationDidReceiveMemoryWarning:))]
		fn did_receive_memory_warning(&self, _app: &AnyObject) {
			tracing::warn!("memory warning");
			if let Some(view) = view().filter(|view| view.is_attached()) {
				view.dispatch(Event::Power(PowerEvent::LowMemory));
			}
		}
	}
);

define_class!(
	// SAFETY:
	// - UIResponder may be subclassed; it is main-thread-only.
	// - `SceneDelegate` has no ivars and does not implement `Drop`.
	#[unsafe(super(UIResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[name = "StencilSceneDelegate"]
	struct SceneDelegate;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for SceneDelegate {}

	// SAFETY: the signatures match `UISceneDelegate`.
	unsafe impl UISceneDelegate for SceneDelegate {
		#[unsafe(method(scene:willConnectToSession:options:))]
		fn will_connect(&self, scene: &UIScene, _session: &AnyObject, connection: &AnyObject) {
			let Some(scene) = scene.downcast_ref::<UIWindowScene>() else {
				return;
			};
			let mtm = self.mtm();
			if let Some((controller, app)) = prepare(mtm) {
				open_window(mtm, scene, &controller);
				attach(controller, app);
			} else if WINDOW.with_borrow(Option::is_none)
				&& let Some(controller) = CONTROLLER.with_borrow(Clone::clone)
			{
				// The app started without a window ([`deliver_or_start`]).
				open_window(mtm, scene, &controller);
			} else {
				return;
			}
			// SAFETY: `URLContexts` returns the set of `UIOpenURLContext`s the
			// scene was launched with, or nil when it was launched without any.
			let contexts: Option<Retained<NSSet<AnyObject>>> =
				unsafe { msg_send![connection, URLContexts] };
			if let Some(contexts) = contexts {
				open_url_contexts(&contexts);
			}
		}

		#[unsafe(method(sceneDidDisconnect:))]
		fn did_disconnect(&self, _scene: &UIScene) {
			tracing::info!("window closed");
			if let Some(view) = view() {
				view.detach();
			}
		}

		#[unsafe(method(sceneDidBecomeActive:))]
		fn did_become_active(&self, _scene: &UIScene) {
			tracing::debug!("scene active");
			if let Some(view) = view() {
				view.set_backgrounded(false);
			}
			deliver(Event::WindowFocus(true));
			if let Some(view) = view() {
				view.activated();
				// Frames in the background painted nothing ([`Host::visible`]):
				// this one shows what changed meanwhile.
				view.request_frame();
			}
			deliver(Event::AppPhase(AppPhase::Active));
			receive_shares();
		}

		#[unsafe(method(sceneWillResignActive:))]
		fn will_resign_active(&self, _scene: &UIScene) {
			tracing::debug!("scene inactive");
			deliver(Event::WindowFocus(false));
			deliver(Event::AppPhase(AppPhase::Inactive));
		}

		#[unsafe(method(sceneWillEnterForeground:))]
		fn will_enter_foreground(&self, _scene: &UIScene) {
			tracing::debug!("app entering foreground");
			grace::end();
			if let Some(view) = view() {
				view.set_backgrounded(false);
			}
		}

		#[unsafe(method(sceneDidEnterBackground:))]
		fn did_enter_background(&self, _scene: &UIScene) {
			tracing::debug!("app entered background");
			if let Some(view) = view() {
				view.set_backgrounded(true);
			}
			deliver(Event::AppPhase(AppPhase::Background));
			grace::entered_background();
		}

		#[unsafe(method(scene:openURLContexts:))]
		fn open_url_contexts(&self, _scene: &UIScene, contexts: &NSSet<AnyObject>) {
			open_url_contexts(contexts);
		}
	}

	// SAFETY: `UIWindowSceneDelegate` adds only optional members.
	unsafe impl UIWindowSceneDelegate for SceneDelegate {}
);

/// Makes the app's view and its controller from the launch options, and
/// hands back the app to [`attach`] to them. `None` once the app started.
fn prepare(mtm: MainThreadMarker) -> Option<(Retained<StencilViewController>, Box<dyn App>)> {
	let (options, app) = PENDING.with_borrow_mut(Option::take)?;
	let view = StencilView::new(mtm, options.background);
	let controller = StencilViewController::new(mtm, view, options.background, options.title);
	CONTROLLER.with_borrow_mut(|slot| *slot = Some(controller.clone()));
	Some((controller, app))
}

/// Opens the window on `scene` with `controller`'s views.
fn open_window(mtm: MainThreadMarker, scene: &UIWindowScene, controller: &StencilViewController) {
	let title = NSString::from_str(&controller.ivars().title.borrow());
	// SAFETY: `initWithWindowScene:` is UIWindow's initializer for a scene;
	// the controller and title setters take their documented types.
	let window: Retained<UIWindow> = unsafe {
		let window: Retained<UIWindow> = msg_send![UIWindow::alloc(mtm), initWithWindowScene: scene];
		let _: () = msg_send![&*window, setRootViewController: controller];
		let _: () = msg_send![scene, setTitle: &*title];
		let _: () = msg_send![&*window, makeKeyAndVisible];
		window
	};
	WINDOW.with_borrow_mut(|slot| *slot = Some(window));
}

/// Attaches `app` to `controller`'s view, then delivers the events that
/// arrived before.
fn attach(controller: Retained<StencilViewController>, app: Box<dyn App>) {
	let view = controller.stencil();
	view.attach(app, Host::new(view.clone(), controller));
	for event in EARLY.with_borrow_mut(std::mem::take) {
		view.dispatch(event);
	}
}

/// Instance variables of [`StencilViewController`].
pub struct ControllerIvars {
	/// The app's view.
	stencil:    Retained<StencilView>,
	/// How far the software keyboard reaches up into the root view, by the
	/// frame UIKit last announced for it (0 while the app's view withholds
	/// it, [`StencilView::withholds_keyboard`]).
	keyboard:   Cell<CGFloat>,
	/// The app's view runs under the home indicator (the app keeps what a
	/// finger needs above it, [`StencilViewController::home_indicator`]).
	under_home: Cell<bool>,
	/// How far the home indicator's area reaches up into the app's view.
	home:       Cell<CGFloat>,
	/// The app's view runs under the status bar (the app keeps its content
	/// below it, [`StencilViewController::status_bar`]).
	under_top:  Cell<bool>,
	/// How far the status bar's area reaches down into the app's view.
	top:        Cell<CGFloat>,
	/// The root view's background (what shows around the app's view).
	background: Cell<stencil_color::Rgba>,
	/// The title the app last gave its window: the scene's, also of one that
	/// connects after the app started.
	title:      RefCell<String>,
}

define_class!(
	// SAFETY:
	// - UIViewController may be subclassed; it is main-thread-only.
	// - `StencilViewController` does not implement `Drop`.
	#[unsafe(super(UIViewController, UIResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = ControllerIvars]
	pub struct StencilViewController;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for StencilViewController {}

	// SAFETY: every signature matches UIViewController's declaration, or is
	// a private notification selector.
	impl StencilViewController {
		#[unsafe(method(viewDidLoad))]
		fn view_did_load(&self) {
			// SAFETY: forwarding the same selector to UIViewController.
			let _: () = unsafe { msg_send![super(self), viewDidLoad] };
			let root = self.root();
			// SAFETY: plain view calls with their documented types.
			unsafe {
				let _: () = msg_send![&*root, addSubview: &**self.ivars().stencil];
				let color = uikit::color(self.ivars().background.get());
				let _: () = msg_send![&*root, setBackgroundColor: &*color];
			}
			let observer: &AnyObject = self;
			// SAFETY: the observer implements the selector taking an
			// NSNotification and lives as long as the window; the name is an
			// immutable UIKit constant.
			unsafe {
				NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
					observer,
					sel!(stencilKeyboardWillChange:),
					Some(UIKeyboardWillChangeFrameNotification),
					None,
				);
			}
		}

		#[unsafe(method(viewDidLayoutSubviews))]
		fn view_did_layout_subviews(&self) {
			// SAFETY: forwarding the same selector to UIViewController.
			let _: () = unsafe { msg_send![super(self), viewDidLayoutSubviews] };
			self.lay_out();
			#[cfg(feature = "camera")]
			super::camera::set_interface_orientation(self.interface_orientation());
		}

		#[unsafe(method(viewSafeAreaInsetsDidChange))]
		fn view_safe_area_insets_did_change(&self) {
			// SAFETY: forwarding the same selector to UIViewController.
			let _: () = unsafe { msg_send![super(self), viewSafeAreaInsetsDidChange] };
			self.lay_out();
		}

		#[unsafe(method(preferredStatusBarStyle))]
		fn preferred_status_bar_style(&self) -> isize {
			let [r, g, b, a] = self.ivars().background.get().0;
			// No color yet (the window's, before its first frame): the glyphs
			// of the system appearance, not the light ones a transparent
			// black would ask for.
			if a <= 0.0 {
				return uikit::STATUS_BAR_DEFAULT;
			}
			let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
			if luminance < 0.5 {
				uikit::STATUS_BAR_LIGHT_CONTENT
			} else {
				uikit::STATUS_BAR_DARK_CONTENT
			}
		}

		#[unsafe(method(stencilKeyboardWillChange:))]
		fn keyboard_will_change(&self, notification: &NSNotification) {
			let overlap = self.keyboard_overlap(notification);
			tracing::debug!(overlap, "keyboard frame");
			if self.ivars().keyboard.replace(overlap) != overlap {
				self.lay_out();
			}
		}
	}
);

impl StencilViewController {
	/// A controller showing `stencil` over `background`, whose window's
	/// scene is named `title`.
	fn new(
		mtm: MainThreadMarker,
		stencil: Retained<StencilView>,
		background: stencil_color::Rgba,
		title: String,
	) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(ControllerIvars {
			stencil,
			keyboard: Cell::new(0.0),
			under_home: Cell::new(false),
			home: Cell::new(0.0),
			under_top: Cell::new(false),
			top: Cell::new(0.0),
			background: Cell::new(background),
			title: RefCell::new(title),
		});
		// SAFETY: `initWithNibName:bundle:` with no nib is UIViewController's
		// designated initializer for a code-built view.
		unsafe {
			msg_send![super(this), initWithNibName: None::<&NSString>, bundle: None::<&AnyObject>]
		}
	}

	/// The app's view.
	pub(crate) fn stencil(&self) -> Retained<StencilView> {
		self.ivars().stencil.clone()
	}

	/// The root view (loaded on first use).
	pub(crate) fn root(&self) -> Retained<UIView> {
		// SAFETY: `view` takes nothing and returns the (loaded) root view.
		unsafe { msg_send![self, view] }
	}

	/// Shows `color` around the app's view and picks the status bar's
	/// text color for it.
	pub(crate) fn set_background(&self, color: stencil_color::Rgba) {
		if self.ivars().background.replace(color) == color {
			return;
		}
		// SAFETY: plain setters with their documented types.
		unsafe {
			let _: () = msg_send![&*self.root(), setBackgroundColor: &*uikit::color(color)];
			let _: () = msg_send![self, setNeedsStatusBarAppearanceUpdate];
		}
	}

	/// Names the window's scene, now or when one connects.
	pub(crate) fn set_title(&self, title: &str) {
		title.clone_into(&mut self.ivars().title.borrow_mut());
		// SAFETY: `view.window.windowScene` may be nil before the window is on
		// screen (messages to nil are no-ops); `setTitle:` takes a string.
		unsafe {
			let window: Option<Retained<UIWindow>> = msg_send![&*self.root(), window];
			if let Some(window) = window {
				let scene: Option<Retained<UIWindowScene>> = msg_send![&*window, windowScene];
				if let Some(scene) = scene {
					let _: () = msg_send![&*scene, setTitle: &*NSString::from_str(title)];
				}
			}
		}
	}

	/// The window scene's `UIInterfaceOrientation`; unknown (0) before the
	/// window is on screen.
	#[cfg(feature = "camera")]
	fn interface_orientation(&self) -> isize {
		// SAFETY: `view.window.windowScene` may be nil before the window is on
		// screen; `interfaceOrientation` takes nothing and returns an
		// NSInteger.
		unsafe {
			let window: Option<Retained<UIWindow>> = msg_send![&*self.root(), window];
			let scene: Option<Retained<UIWindowScene>> =
				window.and_then(|window| msg_send![&*window, windowScene]);
			scene.map_or_default(|scene| msg_send![&*scene, interfaceOrientation])
		}
	}

	/// Whether the software keyboard takes room from the app's view.
	pub(crate) fn keyboard_up(&self) -> bool {
		self.ivars().keyboard.get() > 0.0
	}

	/// Lets the app's view run under the home indicator, down to the
	/// screen's foot while the keyboard is down, or keeps it above.
	pub(crate) fn set_under_home_indicator(&self, under: bool) {
		if self.ivars().under_home.replace(under) != under {
			self.lay_out();
		}
	}

	/// How far the home indicator's area reaches up into the app's view, in
	/// points: its safe-area inset while the view runs under it with the
	/// keyboard down, else 0.
	pub(crate) fn home_indicator(&self) -> f64 {
		self.ivars().home.get()
	}

	/// Lets the app's view run under the status bar, up to the screen's top
	/// edge, or keeps it below.
	pub(crate) fn set_under_status_bar(&self, under: bool) {
		if self.ivars().under_top.replace(under) != under {
			self.lay_out();
		}
	}

	/// How far the status bar's area reaches down into the app's view, in
	/// points: its safe-area inset while the view runs under it, else 0.
	pub(crate) fn status_bar(&self) -> f64 {
		self.ivars().top.get()
	}

	/// Puts the app's view inside the safe area (up to the screen's top edge
	/// when it runs under the status bar, down to its foot when it runs under
	/// the home indicator) and above the keyboard. On the right it runs on
	/// under the safe-area inset (a landscape notch or Dynamic Island, iPhone
	/// Duo's side bar): that strip is the view's overscan
	/// ([`StencilView::set_overscan`]), which the app draws into without
	/// laying its window out there.
	fn lay_out(&self) {
		let root = self.root();
		let bounds = uikit::bounds(&root);
		// SAFETY: `safeAreaInsets` takes nothing and returns `UIEdgeInsets`.
		let insets: uikit::UIEdgeInsets = unsafe { msg_send![&*root, safeAreaInsets] };
		// UIKit announces a keyboard frame before the keyboard moves, and
		// one for a keyboard the view put away (or for its empty input
		// view) can arrive late or never be followed by its hiding: while
		// the view withholds the keyboard, there is none to make room for.
		if self.ivars().stencil.withholds_keyboard() {
			self.ivars().keyboard.set(0.0);
		}
		let keyboard = self.ivars().keyboard.get();
		let (bottom, home) = if self.ivars().under_home.get() {
			(keyboard, (insets.bottom - keyboard).max(0.0))
		} else {
			(insets.bottom.max(keyboard), 0.0)
		};
		self.ivars().home.set(home);
		let (top, status) = if self.ivars().under_top.get() {
			(0.0, insets.top)
		} else {
			(insets.top, 0.0)
		};
		self.ivars().top.set(status);
		let frame = uikit::rect(
			insets.left,
			top,
			(bounds.size.width - insets.left).max(0.0),
			(bounds.size.height - top - bottom).max(0.0),
		);
		// Before the frame: the layout it brings reports the size without it.
		self
			.ivars()
			.stencil
			.set_overscan(insets.right.min(frame.size.width));
		self.ivars().stencil.place_frame(frame);
	}

	/// How far the keyboard of a frame-change `notification` reaches up into
	/// the root view (0 when it leaves the screen or floats beside it).
	fn keyboard_overlap(&self, notification: &NSNotification) -> CGFloat {
		let root = self.root();
		// SAFETY: the notification's user info holds an `NSValue` of the
		// keyboard's end frame under the UIKit key, in the coordinate space
		// of the screen the keyboard is on: the notification's object (iOS
		// 16.1; before, the window's screen), which need not be the main
		// screen. `convertRect:fromCoordinateSpace:` converts it into the
		// root view from that space.
		let frame: Option<CGRect> = unsafe {
			let info: Option<Retained<NSDictionary<NSString, AnyObject>>> =
				msg_send![notification, userInfo];
			info
				.and_then(|info| info.objectForKey(UIKeyboardFrameEndUserInfoKey))
				.map(|value| {
					let screen_rect: CGRect = msg_send![&*value, CGRectValue];
					let object: Option<Retained<AnyObject>> = msg_send![notification, object];
					let screen = object
						.and_then(|object| object.downcast::<UIScreen>().ok())
						.unwrap_or_else(|| uikit::screen(&root));
					let space: Retained<AnyObject> = msg_send![&*screen, coordinateSpace];
					msg_send![&*root, convertRect: screen_rect, fromCoordinateSpace: &*space]
				})
		};
		let Some(frame) = frame else {
			return 0.0;
		};
		let bounds = uikit::bounds(&root);
		let spans_width = frame.origin.x <= bounds.origin.x + 1.0
			&& frame.origin.x + frame.size.width >= bounds.size.width - 1.0;
		if !spans_width {
			return 0.0;
		}
		(bounds.origin.y + bounds.size.height - frame.origin.y).max(0.0)
	}
}
