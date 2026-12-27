//! System notifications through `UNUserNotificationCenter`.
//!
//! Only bundled apps may use the center (an unbundled `cargo run` binary
//! crashes in it), so everything here first checks for a bundle identifier.
//! The first post asks for permission (alert and sound); each post waits for
//! that answer, posting only when allowed, and once permission is known to
//! be denied posts fail right away. Actions become one category per distinct
//! action set, registered together. On macOS clicks reach the window that
//! posted the notification, which removes its notifications when it closes;
//! clicks that relaunch a quit app are not routed (no window posted them).
//! On iOS every click reaches the app's one window, whoever posted the
//! notification: this process, an earlier one, or the system for a remote
//! push (reported under the id in its payload, which is also its APNs
//! collapse id), including the click that launches the app, for which the
//! delegate is installed at launch (`launched`). What came by push is not
//! the app's own word, so a click on it never carries an action, whatever
//! buttons it showed.

use std::{
	cell::RefCell,
	collections::HashMap,
	ptr,
	sync::atomic::{AtomicBool, Ordering},
};

use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::{
	AnyThread, define_class, msg_send,
	rc::{Retained, Weak},
	runtime::{Bool, ProtocolObject},
};
use objc2_foundation::{
	MainThreadMarker, NSArray, NSError, NSObject, NSObjectProtocol, NSSet, NSString,
};
use objc2_user_notifications::{
	UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
	UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
	UNNotificationDefaultActionIdentifier, UNNotificationDismissActionIdentifier,
	UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
	UNNotificationSound, UNPushNotificationTrigger, UNUserNotificationCenter,
	UNUserNotificationCenterDelegate,
};
use parking_lot::Mutex;

use super::view::StencilView;
use crate::{Event, HostError, Notification, NotificationAction, dispatch::Post as _};

/// The last authorization answer was a refusal.
static DENIED: AtomicBool = AtomicBool::new(false);

/// A notification's buttons.
type Actions = Vec<NotificationAction>;

/// Main-thread notification state, created by the first post.
struct State {
	/// The center's delegate, kept alive here (the center holds it weakly).
	#[expect(dead_code, reason = "only owned, never read")]
	delegate:   Retained<NotificationDelegate>,
	/// Each distinct action set and its registered category.
	categories: Vec<(Actions, Retained<UNNotificationCategory>)>,
	/// The window that posted each notification still shown or pending.
	posted:     HashMap<String, Weak<StencilView>>,
}

thread_local! {
	/// Notification state of the main thread (the only one using it).
	static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

define_class!(
	// SAFETY:
	// - NSObject has no subclassing requirements.
	// - `NotificationDelegate` has no ivars and does not implement `Drop`; the
	//   center may call it on any thread.
	#[unsafe(super(NSObject))]
	struct NotificationDelegate;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for NotificationDelegate {}

	// SAFETY: the method signatures match `UNUserNotificationCenterDelegate`.
	unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
		/// Shows notifications while the app is frontmost too, but on iOS
		/// only lists one a host pushed about what the app shows itself.
		#[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
		fn will_present(
			&self,
			_center: &UNUserNotificationCenter,
			notification: &UNNotification,
			handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
		) {
			// Nothing is pushed to a Mac app.
			#[cfg(target_os = "macos")]
			let _ = notification;
			#[cfg(target_os = "ios")]
			if super::push::watched(&notification.request().content().userInfo()) {
				handler.call((UNNotificationPresentationOptions::List,));
				return;
			}
			handler.call((UNNotificationPresentationOptions::Banner
				| UNNotificationPresentationOptions::List
				| UNNotificationPresentationOptions::Sound,));
		}

		/// Routes a click (on the notification or an action) to its window.
		#[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
		fn did_receive(
			&self,
			_center: &UNUserNotificationCenter,
			response: &UNNotificationResponse,
			handler: &DynBlock<dyn Fn()>,
		) {
			let chosen = response.actionIdentifier();
			// SAFETY: immutable UserNotifications constants.
			let (default, dismiss) = unsafe {
				(UNNotificationDefaultActionIdentifier, UNNotificationDismissActionIdentifier)
			};
			if &*chosen != dismiss {
				let request = response.notification().request();
				// Whoever can push to the app chooses a pushed notification's
				// category, identifier and payload: a button on one counts as
				// a plain click, or it could answer a prompt the app never
				// showed.
				let pushed = request.trigger().is_some_and(|trigger| {
					trigger
						.downcast_ref::<UNPushNotificationTrigger>()
						.is_some()
				});
				let id = Some(request.identifier().to_string());
				// And it is known only by the id in its payload, one of its
				// grant's (its identifier too when APNs delivered it under
				// that collapse id): a click on any other reports nothing.
				#[cfg(target_os = "ios")]
				let id = if pushed {
					super::push::pushed_id(&request.content().userInfo())
				} else {
					id
				};
				let action = (!pushed && &*chosen != default).then(|| chosen.to_string());
				if let Some(id) = id {
					DispatchQueue::main().post(move || clicked(id, action));
				}
			}
			handler.call(());
		}
	}
);

impl NotificationDelegate {
	/// A new delegate.
	fn new() -> Retained<Self> {
		let this = Self::alloc().set_ivars(());
		// SAFETY: `NSObject`'s designated initializer.
		unsafe { msg_send![super(this), init] }
	}
}

/// Posts `notification` from `view`'s window (replacing one with its id).
pub fn notify(view: &StencilView, notification: &Notification) -> Result<(), HostError> {
	let center = center().ok_or(HostError::Unsupported)?;
	if DENIED.load(Ordering::Relaxed) {
		// Refresh the answer, so enabling notifications later takes effect.
		authorize(&center, None);
		return Err(HostError::Failed(stencil_i18n::tr!("notification.mac_blocked").into_owned()));
	}
	let content = UNMutableNotificationContent::new();
	content.setTitle(&NSString::from_str(&notification.title));
	if let Some(subtitle) = &notification.subtitle {
		content.setSubtitle(&NSString::from_str(subtitle));
	}
	content.setBody(&NSString::from_str(&notification.body));
	if !notification.silent {
		content.setSound(Some(&UNNotificationSound::defaultSound()));
	}
	let request = STATE.with_borrow_mut(|state| {
		let state = state.get_or_insert_with(|| install(&center));
		if !notification.actions.is_empty() {
			content.setCategoryIdentifier(&category(state, &center, &notification.actions));
		}
		state
			.posted
			.insert(notification.id.clone(), Weak::from(view));
		UNNotificationRequest::requestWithIdentifier_content_trigger(
			&NSString::from_str(&notification.id),
			&content,
			None,
		)
	});
	authorize(&center, Some((notification.id.clone(), request)));
	Ok(())
}

/// Asks for permission to post without posting anything: an iOS app's first
/// notification may be due while it is in the background, where the system
/// would not show the alert.
#[cfg(target_os = "ios")]
pub fn request_permission() {
	if let Some(center) = center() {
		authorize(&center, None);
	}
}

/// Installs the delegate as the app launches: the system hands the click
/// that launched the app only to a delegate set before launching finishes.
#[cfg(target_os = "ios")]
pub fn launched() {
	if let Some(center) = center() {
		STATE.with_borrow_mut(|state| {
			state.get_or_insert_with(|| install(&center));
		});
	}
}

/// Removes the notification `id`, shown or pending.
pub fn remove(id: &str) {
	if !bundled() {
		return;
	}
	STATE.with_borrow_mut(|state| {
		if let Some(state) = state {
			state.posted.remove(id);
		}
	});
	withdraw(&[NSString::from_str(id)]);
}

/// Removes the notifications `view`'s window posted (it is closing).
pub fn window_closed(view: &StencilView) {
	let ids: Vec<_> = STATE.with_borrow_mut(|state| {
		let Some(state) = state else {
			return Vec::new();
		};
		state
			.posted
			.extract_if(|_, poster| poster.load().is_none_or(|poster| ptr::eq(&*poster, view)))
			.map(|(id, _)| NSString::from_str(&id))
			.collect()
	});
	if !ids.is_empty() {
		withdraw(&ids);
	}
}

/// Whether the app runs from a bundle (the center needs one).
fn bundled() -> bool {
	super::main_bundle().is_some_and(|bundle| bundle.bundleIdentifier().is_some())
}

/// The notification center, or `None` for an unbundled app.
fn center() -> Option<Retained<UNUserNotificationCenter>> {
	bundled().then(UNUserNotificationCenter::currentNotificationCenter)
}

/// Fresh state: installs the delegate on `center`.
fn install(center: &UNUserNotificationCenter) -> State {
	let delegate = NotificationDelegate::new();
	center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
	State { delegate, categories: Vec::new(), posted: HashMap::new() }
}

/// The identifier of the category offering `actions`, registering a new
/// category (with every earlier one) for a new action set.
fn category(
	state: &mut State,
	center: &UNUserNotificationCenter,
	actions: &[NotificationAction],
) -> Retained<NSString> {
	if let Some((_, category)) = state.categories.iter().find(|(set, _)| set == actions) {
		return category.identifier();
	}
	let identifier = NSString::from_str(&format!("stencil.actions.{}", state.categories.len()));
	let buttons: Vec<_> = actions
		.iter()
		.map(|action| {
			UNNotificationAction::actionWithIdentifier_title_options(
				&NSString::from_str(&action.id),
				&NSString::from_str(&action.label),
				if action.unlock {
					UNNotificationActionOptions::AuthenticationRequired
				} else {
					UNNotificationActionOptions::empty()
				},
			)
		})
		.collect();
	let category = UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
		&identifier,
		&NSArray::from_retained_slice(&buttons),
		&NSArray::new(),
		UNNotificationCategoryOptions::empty(),
	);
	state.categories.push((actions.to_vec(), category));
	let all: Vec<_> = state
		.categories
		.iter()
		.map(|(_, category)| category.clone())
		.collect();
	center.setNotificationCategories(&NSSet::from_retained_slice(&all));
	identifier
}

/// Asks for permission (the system prompts only the first time) and records
/// the answer; then, on the main thread, posts `request` (its id first) if
/// allowed and still wanted, or forgets it.
fn authorize(
	center: &UNUserNotificationCenter,
	request: Option<(String, Retained<UNNotificationRequest>)>,
) {
	let request = request
		.zip(MainThreadMarker::new())
		.map(|(request, mtm)| MainThreadBound::new(request, mtm));
	let held = Mutex::new(request);
	let handler = RcBlock::new(move |granted: Bool, error: *mut NSError| {
		let granted = granted.as_bool();
		// SAFETY: the handler receives nil or a valid NSError.
		if let Some(error) = unsafe { error.as_ref() } {
			tracing::warn!(
				error = %error.localizedDescription(),
				"notification authorization failed"
			);
		} else if !granted {
			tracing::debug!("notification authorization denied");
		}
		DENIED.store(!granted, Ordering::Relaxed);
		let Some(request) = held.lock().take() else {
			return;
		};
		DispatchQueue::main().post(move || {
			let Some(mtm) = MainThreadMarker::new() else {
				return;
			};
			let (id, request) = request.into_inner(mtm);
			let wanted = STATE.with_borrow_mut(|state| {
				let posted = &mut state.as_mut()?.posted;
				if granted {
					Some(posted.contains_key(&id))
				} else {
					posted.remove(&id).map(|_| false)
				}
			});
			if wanted == Some(true) {
				let posted = RcBlock::new(|error: *mut NSError| {
					// SAFETY: the handler receives nil or a valid NSError.
					if let Some(error) = unsafe { error.as_ref() } {
						tracing::warn!(
							error = %error.localizedDescription(),
							"cannot post the notification"
						);
					}
				});
				UNUserNotificationCenter::currentNotificationCenter()
					.addNotificationRequest_withCompletionHandler(&request, Some(&posted));
			}
		});
	});
	center.requestAuthorizationWithOptions_completionHandler(
		UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
		&handler,
	);
}

/// Removes the notifications `ids` from Notification Center and the pending
/// queue.
fn withdraw(ids: &[Retained<NSString>]) {
	let center = UNUserNotificationCenter::currentNotificationCenter();
	let ids = NSArray::from_retained_slice(ids);
	center.removeDeliveredNotificationsWithIdentifiers(&ids);
	center.removePendingNotificationRequestsWithIdentifiers(&ids);
}

/// Delivers a click on notification `id` to the window that posted it.
#[cfg(target_os = "macos")]
fn clicked(id: String, action: Option<String>) {
	let poster = STATE.with_borrow_mut(|state| state.as_mut()?.posted.remove(&id));
	if let Some(view) = poster.and_then(|poster| poster.load()) {
		view.dispatch(Event::NotificationClicked { id, action });
	}
}

/// Delivers a click on notification `id` to the app, once its window exists.
#[cfg(target_os = "ios")]
fn clicked(id: String, action: Option<String>) {
	STATE.with_borrow_mut(|state| {
		if let Some(state) = state {
			state.posted.remove(&id);
		}
	});
	super::app::deliver(Event::NotificationClicked { id, action });
}
