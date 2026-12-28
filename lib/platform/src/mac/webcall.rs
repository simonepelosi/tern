//! Driven pages ([`WebCall`]): a [`Driver`] per web view, made by its first
//! call, runs the calls and becomes the page's navigation and UI delegate
//! (in the [`Watcher`](super::webview)'s place), its downloads' delegate and
//! the `stencil` / `stencilFrame` script message handler in the page world
//! and the host's isolated world.
//!
//! As delegate it reports what the page does ([`WebPageEvent`]) and applies
//! the settings calls made: dialogs held for [`WebCall::Dialog`] (the engine's
//! answers otherwise), file choosers held for [`WebCall::Files`], downloads
//! saved into [`WebCall::Downloads`]' directory, [`WebCall::Allow`]'s hosts
//! (a content rule list blocks other subresources, the navigation policy
//! other navigations), [`WebCall::Credentials`] and [`WebCall::Insecure`] for
//! authentication challenges. Its navigation policy is the engine's
//! default otherwise, except that addresses `WebKit` cannot load (`mailto:`,
//! custom schemes) are dropped instead of opened in another app.
//!
//! [`WebCall::Eval`] runs through `callAsyncJavaScript`, wrapped so the
//! result comes back as JSON text and a thrown value with its name,
//! message and stack.

use std::{cell::RefCell, collections::HashMap, path::PathBuf, rc::Rc};

use block2::{DynBlock, RcBlock};
use objc2::{
	ClassType, DefinedClass, MainThreadOnly, Message, define_class, msg_send,
	rc::{Retained, Weak},
	runtime::{AnyObject, Bool, NSObject, ProtocolObject},
};
use objc2_app_kit::{
	NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSMenu,
};
use objc2_foundation::{
	NSArray, NSDictionary, NSError, NSHTTPURLResponse, NSObjectProtocol, NSString, NSURL,
	NSURLAuthenticationChallenge, NSURLAuthenticationMethodServerTrust, NSURLCredential,
	NSURLCredentialPersistence, NSURLProtectionSpace, NSURLResponse,
	NSURLSessionAuthChallengeDisposition,
};
use objc2_web_kit::{
	WKContentRuleList, WKContentRuleListStore, WKContentWorld, WKDownload, WKDownloadDelegate,
	WKFrameInfo, WKNavigation, WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate,
	WKNavigationResponse, WKNavigationResponsePolicy, WKOpenPanelParameters, WKScriptMessage,
	WKScriptMessageHandler, WKUIDelegate, WKUserContentController, WKUserScript,
	WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration, WKWindowFeatures,
};

use super::{
	webcapture, webinput, webstore,
	webview::{Target, WebView, isolated_world},
};
use crate::{
	DialogKind, DownloadState, WebAnswer, WebCall, WebPageEvent, WebScript, WebViewEvent, WebWorld,
	webdrive::{
		ARGS, AllowedHosts, FRAME, MESSAGE, eval_body, fnv, tagged, unique_path, web_scratch,
	},
};

/// A JavaScript dialog waiting for its answer.
enum Dialog {
	/// `alert()`.
	Alert(RcBlock<dyn Fn()>),
	/// `confirm()`.
	Confirm(RcBlock<dyn Fn(Bool)>),
	/// `prompt()`, with its default answer.
	Prompt(RcBlock<dyn Fn(*mut NSString)>, Option<String>),
	/// Leaving a page that asks to stay.
	BeforeUnload(RcBlock<dyn Fn(Bool)>),
}

impl Dialog {
	/// Answers it: accepted (a prompt with `text`, else its default) or
	/// dismissed.
	fn answer(self, accept: bool, text: Option<String>) {
		match self {
			Self::Alert(done) => done.call(()),
			Self::Confirm(done) | Self::BeforeUnload(done) => done.call((Bool::new(accept),)),
			Self::Prompt(done, default) => match text.or(default).filter(|_| accept) {
				Some(text) => done.call((Retained::as_ptr(&NSString::from_str(&text)).cast_mut(),)),
				None => done.call((std::ptr::null_mut(),)),
			},
		}
	}

	/// Answers it as the engine does: an alert dismissed, a confirm or
	/// prompt refused, a page left.
	fn default(self) {
		let accept = matches!(self, Self::Alert(_) | Self::BeforeUnload(_));
		self.answer(accept, None);
	}
}

/// A download being saved.
struct Download {
	/// The engine's download.
	engine: Retained<WKDownload>,
	/// Its id in reports.
	id:     u64,
	/// Where it comes from.
	url:    String,
	/// Where it is saved, once decided.
	path:   Option<PathBuf>,
}

/// What a driver keeps between calls.
#[derive(Default)]
struct Drive {
	/// Frames the page named ([`WebPageEvent::Frame`]).
	frames:      HashMap<String, Retained<WKFrameInfo>>,
	/// Dialogs are held for [`WebCall::Dialog`].
	dialogs:     bool,
	/// The dialog held.
	dialog:      Option<Dialog>,
	/// The file chooser held.
	chooser:     Option<RcBlock<dyn Fn(*mut NSArray<NSURL>)>>,
	/// Where downloads go.
	downloads:   Option<PathBuf>,
	/// Downloads in progress.
	loads:       Vec<Download>,
	/// The last download id given.
	last_load:   u64,
	/// The hosts navigations may go to.
	allow:       Option<AllowedHosts>,
	/// The content rule list in force for them.
	rules:       Option<Retained<WKContentRuleList>>,
	/// Bumped by every [`WebCall::Allow`]: a compiled list older than the
	/// latest call is dropped.
	allow_calls: u64,
	/// HTTP authentication's user name and password.
	credentials: Option<(String, String)>,
	/// Invalid TLS certificates are accepted.
	insecure:    bool,
	/// The app's scripts ([`WebCall::Scripts`]).
	scripts:     Vec<Retained<WKUserScript>>,
}

/// Instance variables of [`Driver`].
pub struct DriverIvars {
	/// Where the page reports.
	target:  Target,
	/// The page's view (the content controller keeps the driver, which
	/// must not keep the view).
	web:     Weak<WebView>,
	/// The button held between input calls.
	pressed: webinput::Pressed,
	/// The rest.
	drive:   RefCell<Drive>,
}

define_class!(
	// SAFETY:
	// - NSObject has no subclassing requirements.
	// - `Driver` does not implement `Drop`; `close` answers what it holds.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = DriverIvars]
	pub struct Driver;

	// SAFETY: the signatures match `WKUIDelegatePrivate`'s, which `WebKit`
	// calls when the delegate responds to them.
	impl Driver {
		#[unsafe(method(_webView:runBeforeUnloadConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
		fn before_unload(
			&self,
			_web: &WKWebView,
			message: &NSString,
			frame: &WKFrameInfo,
			done: &DynBlock<dyn Fn(Bool)>,
		) {
			self.dialog(DialogKind::BeforeUnload, message, None, frame, Dialog::BeforeUnload(done.copy()));
		}

		#[unsafe(method(_webView:getContextMenuFromProposedMenu:forElement:userInfo:completionHandler:))]
		fn context_menu(
			&self,
			web: &WKWebView,
			menu: &NSMenu,
			_element: &AnyObject,
			_info: Option<&AnyObject>,
			done: &DynBlock<dyn Fn(*mut NSMenu)>,
		) {
			// A played secondary click shows no menu; the user's show theirs.
			let menu = if webinput::played_menu_click(web) {
				std::ptr::null_mut()
			} else {
				std::ptr::from_ref(menu).cast_mut()
			};
			done.call((menu,));
		}
	}

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for Driver {}

	// SAFETY: the method signatures match `WKNavigationDelegate`.
	unsafe impl WKNavigationDelegate for Driver {
		#[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
		fn did_fail_provisional(&self, web: &WKWebView, _navigation: Option<&WKNavigation>, error: &NSError) {
			self.ivars().target.page_failed(web, error);
		}

		#[unsafe(method(webView:didFailNavigation:withError:))]
		fn did_fail(&self, web: &WKWebView, _navigation: Option<&WKNavigation>, error: &NSError) {
			self.ivars().target.page_failed(web, error);
		}

		#[unsafe(method(webView:didCommitNavigation:))]
		fn did_commit(&self, web: &WKWebView, _navigation: Option<&WKNavigation>) {
			tracing::debug!(id = self.ivars().target.id(), "web view navigation committed");
			// The new document's frames are new.
			self.ivars().drive.borrow_mut().frames.clear();
			self.page(WebPageEvent::Committed(address(web)));
		}

		#[unsafe(method(webView:didFinishNavigation:))]
		fn did_finish(&self, web: &WKWebView, _navigation: Option<&WKNavigation>) {
			tracing::debug!(id = self.ivars().target.id(), "web view navigation finished");
			// As the watcher it stands in for: the load finishing stands in
			// for the first paint.
			self.ivars().target.report(WebViewEvent::Painted);
			self.page(WebPageEvent::Loaded(address(web)));
		}

		#[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
		fn decide_action(
			&self,
			web: &WKWebView,
			action: &WKNavigationAction,
			decide: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
		) {
			// SAFETY: plain property reads of a live action.
			let local = unsafe { action.request() }.URL().is_some_and(|url| url.isFileURL());
			crate::webkit_encoding::read_unnamed_as_utf8(web, local);
			decide.call((self.action_policy(action),));
		}

		#[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
		fn decide_response(
			&self,
			_web: &WKWebView,
			response: &WKNavigationResponse,
			decide: &DynBlock<dyn Fn(WKNavigationResponsePolicy)>,
		) {
			decide.call((self.response_policy(response),));
		}

		#[unsafe(method(webView:didReceiveAuthenticationChallenge:completionHandler:))]
		fn challenged(
			&self,
			_web: &WKWebView,
			challenge: &NSURLAuthenticationChallenge,
			done: &DynBlock<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>,
		) {
			let (disposition, credential) = self.answer_challenge(challenge);
			let credential = credential.as_ref().map_or(std::ptr::null_mut(), |c| Retained::as_ptr(c).cast_mut());
			done.call((disposition, credential));
		}

		#[unsafe(method(webView:navigationAction:didBecomeDownload:))]
		fn action_download(&self, _web: &WKWebView, _action: &WKNavigationAction, download: &WKDownload) {
			self.adopt(download);
		}

		#[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
		fn response_download(&self, _web: &WKWebView, _response: &WKNavigationResponse, download: &WKDownload) {
			self.adopt(download);
		}
	}

	// SAFETY: the method signatures match `WKUIDelegate`.
	unsafe impl WKUIDelegate for Driver {
		#[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
		fn create_web_view(
			&self,
			_web: &WKWebView,
			_configuration: &WKWebViewConfiguration,
			action: &WKNavigationAction,
			_features: &WKWindowFeatures,
		) -> Option<Retained<WKWebView>> {
			self.ivars().target.new_window(action);
			None
		}

		#[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
		fn alert(&self, _web: &WKWebView, message: &NSString, frame: &WKFrameInfo, done: &DynBlock<dyn Fn()>) {
			self.dialog(DialogKind::Alert, message, None, frame, Dialog::Alert(done.copy()));
		}

		#[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
		fn confirm(&self, _web: &WKWebView, message: &NSString, frame: &WKFrameInfo, done: &DynBlock<dyn Fn(Bool)>) {
			self.dialog(DialogKind::Confirm, message, None, frame, Dialog::Confirm(done.copy()));
		}

		#[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
		fn prompt(
			&self,
			_web: &WKWebView,
			message: &NSString,
			default: Option<&NSString>,
			frame: &WKFrameInfo,
			done: &DynBlock<dyn Fn(*mut NSString)>,
		) {
			let default = default.map(|d| d.to_string());
			let held = Dialog::Prompt(done.copy(), default.clone());
			self.dialog(DialogKind::Prompt, message, default, frame, held);
		}

		#[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
		fn open_panel(
			&self,
			_web: &WKWebView,
			parameters: &WKOpenPanelParameters,
			_frame: &WKFrameInfo,
			done: &DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
		) {
			if let Some(earlier) = self.ivars().drive.borrow_mut().chooser.replace(done.copy()) {
				earlier.call((std::ptr::null_mut(),));
			}
			// SAFETY: plain property reads.
			let (multiple, directories) =
				unsafe { (parameters.allowsMultipleSelection(), parameters.allowsDirectories()) };
			self.page(WebPageEvent::Chooser { multiple, directories });
		}
	}

	// SAFETY: the method signature matches `WKScriptMessageHandler`.
	unsafe impl WKScriptMessageHandler for Driver {
		#[unsafe(method(userContentController:didReceiveScriptMessage:))]
		fn received(&self, _content: &WKUserContentController, message: &WKScriptMessage) {
			self.message(message);
		}
	}

	// SAFETY: the method signatures match `WKDownloadDelegate`.
	unsafe impl WKDownloadDelegate for Driver {
		#[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
		fn destination(
			&self,
			download: &WKDownload,
			_response: &NSURLResponse,
			name: &NSString,
			done: &DynBlock<dyn Fn(*mut NSURL)>,
		) {
			match self.destination_for(download, &name.to_string()) {
				Some(path) => {
					let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
					done.call((Retained::as_ptr(&url).cast_mut(),));
				},
				None => done.call((std::ptr::null_mut(),)),
			}
		}

		#[unsafe(method(downloadDidFinish:))]
		fn download_finished(&self, download: &WKDownload) {
			self.download_ended(download, DownloadState::Finished);
		}

		#[unsafe(method(download:didFailWithError:resumeData:))]
		fn download_failed(&self, download: &WKDownload, error: &NSError, _resume: Option<&objc2_foundation::NSData>) {
			tracing::debug!(
				id = self.ivars().target.id(),
				code = error.code(),
				domain = %error.domain(),
				"web view download failed"
			);
			self.download_ended(download, DownloadState::Failed(error.localizedDescription().to_string()));
		}
	}
);

impl Driver {
	/// Starts driving `web`'s page, reporting to `target`: the driver
	/// becomes its delegates and message handler.
	pub fn drive(web: &Retained<WebView>, target: Target) -> Retained<Self> {
		tracing::debug!(id = target.id(), "web view driven");
		let this = web.mtm().alloc::<Self>().set_ivars(DriverIvars {
			target,
			web: Weak::from_retained(web),
			pressed: webinput::Pressed::default(),
			drive: RefCell::new(Drive::default()),
		});
		// SAFETY: plain NSObject `init` on a freshly allocated instance.
		let this: Retained<Self> = unsafe { msg_send![super(this), init] };
		// SAFETY: WebKit holds its delegates weakly (the view's entry keeps
		// the driver) and the content controller its handlers strongly
		// (`close` removes them); main-thread calls with valid arguments.
		unsafe {
			web.setNavigationDelegate(Some(ProtocolObject::from_ref(&*this)));
			web.setUIDelegate(Some(ProtocolObject::from_ref(&*this)));
			let content = web.configuration().userContentController();
			for world in worlds(web) {
				for name in [MESSAGE, FRAME] {
					content.addScriptMessageHandler_contentWorld_name(
						ProtocolObject::from_ref(&*this),
						&world,
						&NSString::from_str(name),
					);
				}
			}
		}
		this
	}

	/// Answers what it holds with the engine's answers and removes its
	/// message handlers.
	pub fn close(&self) {
		let (dialog, chooser) = {
			let mut drive = self.ivars().drive.borrow_mut();
			(drive.dialog.take(), drive.chooser.take())
		};
		tracing::debug!(
			id = self.ivars().target.id(),
			dialog = dialog.is_some(),
			chooser = chooser.is_some(),
			"web view driver closed"
		);
		if let Some(dialog) = dialog {
			dialog.default();
		}
		if let Some(chooser) = chooser {
			chooser.call((std::ptr::null_mut(),));
		}
		if let Some(web) = self.ivars().web.load() {
			// SAFETY: removing the handlers `drive` added, on the main thread.
			unsafe {
				let content = web.configuration().userContentController();
				for world in worlds(&web) {
					for name in [MESSAGE, FRAME] {
						content.removeScriptMessageHandlerForName_contentWorld(
							&NSString::from_str(name),
							&world,
						);
					}
				}
			}
		}
	}

	/// The app's scripts ([`WebCall::Scripts`]).
	pub fn scripts(&self) -> std::cell::Ref<'_, [Retained<WKUserScript>]> {
		std::cell::Ref::map(self.ivars().drive.borrow(), |drive| drive.scripts.as_slice())
	}

	/// Replaces the app's scripts (the view installs them).
	pub fn set_scripts(&self, scripts: &[WebScript]) {
		let mtm = self.mtm();
		let made = scripts
			.iter()
			.map(|script| {
				let time = if script.at_end {
					WKUserScriptInjectionTime::AtDocumentEnd
				} else {
					WKUserScriptInjectionTime::AtDocumentStart
				};
				// SAFETY: a fresh script with a valid source and world.
				unsafe {
					WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
						mtm.alloc(),
						&NSString::from_str(&script.source),
						time,
						!script.all_frames,
						&world(script.world, mtm),
					)
				}
			})
			.collect();
		self.ivars().drive.borrow_mut().scripts = made;
	}

	/// Runs `op` (not [`WebCall::Scripts`], which the view runs); `None` when
	/// the answer follows as [`WebViewEvent::Answer`].
	pub fn call(&self, call: u64, op: WebCall) -> Option<Result<WebAnswer, String>> {
		let iv = self.ivars();
		let Some(web) = iv.web.load() else {
			return Some(Err(stencil_i18n::tr!("web_error.page_gone").into_owned()));
		};
		let _span = tracing::trace_span!("web_call", id = iv.target.id(), call).entered();
		let target = || iv.target.clone();
		let done = Some(Ok(WebAnswer::Done));
		// SAFETY (every block below): main-thread WebKit calls with valid
		// arguments; completion blocks are copied by WebKit and called on
		// the main thread.
		match op {
			WebCall::Find { text, backwards } => {
				let target = target();
				crate::webcall::wk_find(&web, &text, backwards, move |answer| {
					target.report(WebViewEvent::Answer { call, result: Ok(answer) });
				});
				None
			},
			WebCall::Eval { function, args, world: in_world, frame } => {
				let frame = match frame {
					None => None,
					Some(name) => match iv.drive.borrow().frames.get(&name) {
						Some(frame) => Some(frame.clone()),
						None => return Some(Err(format!("eval: no frame named {name:?}"))),
					},
				};
				eval(
					&web,
					&function,
					&args,
					&world(in_world, self.mtm()),
					frame.as_deref(),
					target(),
					call,
				);
				None
			},
			WebCall::Capture { rect, full, scale, format } => {
				webcapture::capture(&web, rect.map(Into::into), full, scale, format, target(), call)
			},
			WebCall::Pdf => {
				webcapture::pdf(&web, target(), call);
				None
			},
			WebCall::Input(steps) => {
				webinput::play(&web, steps, Rc::clone(&iv.pressed), target(), call)
			},
			WebCall::Edit(edit) => {
				webinput::edit_page(&web, edit);
				done
			},
			WebCall::Cookies => {
				webstore::all(&cookie_store(&web), target(), call);
				None
			},
			WebCall::SetCookie(cookie) => webstore::set(&cookie_store(&web), &cookie, target(), call),
			WebCall::DeleteCookie { name, domain, path } => {
				webstore::delete(&cookie_store(&web), name, domain, path, target(), call);
				None
			},
			// The view runs it (it keeps its own script beside the app's).
			WebCall::Scripts(_) => done,
			WebCall::Agent(agent) => {
				// SAFETY: a plain property write.
				unsafe { web.setCustomUserAgent(agent.map(|a| NSString::from_str(&a)).as_deref()) };
				done
			},
			WebCall::Appearance(dark) => {
				let appearance = dark.and_then(|dark| {
					// SAFETY: immutable AppKit appearance-name constants.
					let name = unsafe {
						if dark {
							NSAppearanceNameDarkAqua
						} else {
							NSAppearanceNameAqua
						}
					};
					NSAppearance::appearanceNamed(name)
				});
				web.setAppearance(appearance.as_deref());
				// The page learns it with its next presentation.
				let target = target();
				webinput::after_presentation(&web, move || {
					target.report(WebViewEvent::Answer { call, result: Ok(WebAnswer::Done) });
				});
				None
			},
			WebCall::Media(media) => {
				// SAFETY: a plain property write.
				unsafe { web.setMediaType(media.map(|m| NSString::from_str(&m)).as_deref()) };
				done
			},
			WebCall::Dialogs(report) => {
				let held = {
					let mut drive = iv.drive.borrow_mut();
					drive.dialogs = report;
					if report { None } else { drive.dialog.take() }
				};
				if let Some(held) = held {
					held.default();
				}
				done
			},
			WebCall::Dialog { accept, text } => {
				let held = iv.drive.borrow_mut().dialog.take();
				match held {
					Some(held) => {
						held.answer(accept, text);
						done
					},
					None => Some(Err(stencil_i18n::tr!("web_error.no_open_dialog").into_owned())),
				}
			},
			WebCall::Files(paths) => {
				let held = iv.drive.borrow_mut().chooser.take();
				let Some(held) = held else {
					return Some(Err(stencil_i18n::tr!("web_error.no_file_chooser").into_owned()));
				};
				match paths {
					Some(paths) => {
						let urls: Vec<_> = paths
							.iter()
							.map(|p| NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy())))
							.collect();
						let urls = NSArray::from_retained_slice(&urls);
						held.call((Retained::as_ptr(&urls).cast_mut(),));
					},
					None => held.call((std::ptr::null_mut(),)),
				}
				done
			},
			WebCall::Downloads(dir) => {
				iv.drive.borrow_mut().downloads = dir;
				done
			},
			WebCall::Allow(hosts) => self.allow(&web, hosts, call),
			WebCall::Credentials(credentials) => {
				iv.drive.borrow_mut().credentials = credentials;
				done
			},
			WebCall::Insecure(insecure) => {
				iv.drive.borrow_mut().insecure = insecure;
				done
			},
		}
	}

	/// Reports `event`.
	fn page(&self, event: WebPageEvent) {
		self.ivars().target.report(WebViewEvent::Page(event));
	}

	/// A dialog opened: held and reported while dialogs are reported, else
	/// answered as the engine does.
	fn dialog(
		&self,
		kind: DialogKind,
		message: &NSString,
		default: Option<String>,
		frame: &WKFrameInfo,
		held: Dialog,
	) {
		tracing::debug!(
			id = self.ivars().target.id(),
			kind = ?kind,
			held = self.ivars().drive.borrow().dialogs,
			"web page dialog opened"
		);
		let earlier = {
			let mut drive = self.ivars().drive.borrow_mut();
			if !drive.dialogs {
				drop(drive);
				held.default();
				return;
			}
			drive.dialog.replace(held)
		};
		if let Some(earlier) = earlier {
			earlier.default();
		}
		// SAFETY: plain property reads.
		let url = unsafe { frame.request() }
			.URL()
			.and_then(|u| u.absoluteString())
			.map_or_default(|u| u.to_string());
		self.page(WebPageEvent::Dialog { kind, message: message.to_string(), default, url });
	}

	/// A script message: reported, and a frame's name remembered.
	fn message(&self, message: &WKScriptMessage) {
		// SAFETY: plain property reads of a live message.
		let (name, body, frame, from) =
			unsafe { (message.name(), message.body(), message.frameInfo(), message.world()) };
		let Some(body) = body.downcast_ref::<NSString>().map(|b| b.to_string()) else {
			tracing::debug!(id = self.ivars().target.id(), "script message body is not a string");
			return;
		};
		// SAFETY: plain property reads.
		let (main, url) = unsafe { (frame.isMainFrame(), frame.request().URL()) };
		let url = url
			.and_then(|u| u.absoluteString())
			.map_or_default(|u| u.to_string());
		// SAFETY: a plain property read.
		let isolated =
			unsafe { from.name() }.is_some_and(|n| n.to_string() == crate::webview::SCRIPT_WORLD);
		let world = if isolated {
			WebWorld::Isolated
		} else {
			WebWorld::Page
		};
		tracing::trace!(bytes = body.len(), main, isolated, "script message");
		if name.to_string() == FRAME {
			self
				.ivars()
				.drive
				.borrow_mut()
				.frames
				.insert(body.clone(), frame);
			self.page(WebPageEvent::Frame { name: body, main, url });
		} else {
			self.page(WebPageEvent::Message { body, world, main, url });
		}
	}

	/// The policy for navigation `action`.
	fn action_policy(&self, action: &WKNavigationAction) -> WKNavigationActionPolicy {
		// SAFETY: plain property reads of a live action.
		let (request, download) = unsafe { (action.request(), action.shouldPerformDownload()) };
		let url = request.URL();
		let address = url
			.as_ref()
			.and_then(|u| u.absoluteString())
			.map_or_default(|u| u.to_string());
		let drive = self.ivars().drive.borrow();
		if drive
			.allow
			.as_ref()
			.is_some_and(|allow| !allow.permits(&address))
		{
			drop(drive);
			tracing::debug!(id = self.ivars().target.id(), "navigation blocked by the allow list");
			self.page(WebPageEvent::Blocked(address));
			return WKNavigationActionPolicy::Cancel;
		}
		if download {
			return if drive.downloads.is_some() {
				WKNavigationActionPolicy::Download
			} else {
				tracing::debug!(id = self.ivars().target.id(), "download refused: downloads are off");
				WKNavigationActionPolicy::Cancel
			};
		}
		let scheme = url.as_ref().and_then(|u| u.scheme());
		// SAFETY: a class method on the main thread.
		let loadable = scheme.is_none_or(|s| unsafe { WKWebView::handlesURLScheme(&s, self.mtm()) });
		if loadable {
			WKNavigationActionPolicy::Allow
		} else {
			tracing::debug!(
				id = self.ivars().target.id(),
				scheme = ?url.as_ref().and_then(|u| u.scheme()),
				"navigation dropped: the engine cannot load the scheme"
			);
			WKNavigationActionPolicy::Cancel
		}
	}

	/// Reports navigation `response` and decides it: shown when the engine
	/// can show it, else saved while downloads are, else dropped.
	fn response_policy(&self, response: &WKNavigationResponse) -> WKNavigationResponsePolicy {
		// SAFETY: plain property reads of a live response.
		let (main, answer, shows) =
			unsafe { (response.isForMainFrame(), response.response(), response.canShowMIMEType()) };
		let url = answer
			.URL()
			.and_then(|u| u.absoluteString())
			.map_or_default(|u| u.to_string());
		let mime = answer.MIMEType().map_or_default(|m| m.to_string());
		let (status, headers) = match answer.downcast_ref::<NSHTTPURLResponse>() {
			Some(http) => {
				let fields = http.allHeaderFields();
				let (keys, values) = fields.to_vecs();
				let headers = keys
					.iter()
					.zip(values.iter())
					.filter_map(|(k, v)| {
						let k = k.downcast_ref::<NSString>()?.to_string();
						let v = v.downcast_ref::<NSString>()?.to_string();
						Some((k, v))
					})
					.collect();
				(u16::try_from(http.statusCode()).unwrap_or(0), headers)
			},
			None => (0, Vec::new()),
		};
		let attachment = headers.iter().any(|(k, v): &(String, String)| {
			k.eq_ignore_ascii_case("content-disposition")
				&& v
					.trim_start()
					.to_ascii_lowercase()
					.starts_with("attachment")
		});
		self.page(WebPageEvent::Response { url, status, mime, headers, main });
		let saving = self.ivars().drive.borrow().downloads.is_some();
		if saving && (attachment || !shows) {
			WKNavigationResponsePolicy::Download
		} else if shows {
			WKNavigationResponsePolicy::Allow
		} else {
			tracing::debug!(id = self.ivars().target.id(), main, "navigation response dropped");
			WKNavigationResponsePolicy::Cancel
		}
	}

	/// Answers an authentication challenge: the credentials for HTTP
	/// authentication (once), the server's certificate while insecure, the
	/// engine's default otherwise.
	fn answer_challenge(
		&self,
		challenge: &NSURLAuthenticationChallenge,
	) -> (NSURLSessionAuthChallengeDisposition, Option<Retained<NSURLCredential>>) {
		let default = (NSURLSessionAuthChallengeDisposition::PerformDefaultHandling, None);
		// `WebKit`'s challenge forwards its methods to the one it wraps.
		// SAFETY: `protectionSpace` returns an autoreleased protection
		// space, `previousFailureCount` an `NSInteger`.
		let (space, failures) = unsafe {
			let space: *mut NSURLProtectionSpace =
				unverified(challenge, objc2::sel!(protectionSpace), ());
			let failures: isize = unverified(challenge, objc2::sel!(previousFailureCount), ());
			(Retained::retain(space), failures)
		};
		let Some(space) = space else {
			return default;
		};
		let method = space.authenticationMethod();
		let drive = self.ivars().drive.borrow();
		// SAFETY: an immutable Foundation constant.
		if &*method == unsafe { NSURLAuthenticationMethodServerTrust } {
			if !drive.insecure {
				return default;
			}
			// SAFETY: a server-trust protection space has a `SecTrustRef`
			// (objc2 knows no `SecTrustRef` encoding: unverified sends);
			// `credentialForTrust:` takes it and returns an autoreleased
			// credential.
			let credential: Option<Retained<NSURLCredential>> = unsafe {
				let trust: *mut std::ffi::c_void = unverified(&*space, objc2::sel!(serverTrust), ());
				if trust.is_null() {
					None
				} else {
					let class: &AnyObject = NSURLCredential::class().as_ref();
					let credential: *mut NSURLCredential =
						unverified(class, objc2::sel!(credentialForTrust:), (trust,));
					Retained::retain(credential)
				}
			};
			return match credential {
				Some(credential) => {
					tracing::debug!(
						id = self.ivars().target.id(),
						"accepting the server's certificate (insecure)"
					);
					(NSURLSessionAuthChallengeDisposition::UseCredential, Some(credential))
				},
				None => default,
			};
		}
		match &drive.credentials {
			Some((user, password)) if failures == 0 => {
				tracing::debug!(id = self.ivars().target.id(), "answering an http authentication");
				let credential = NSURLCredential::credentialWithUser_password_persistence(
					&NSString::from_str(user),
					&NSString::from_str(password),
					NSURLCredentialPersistence::ForSession,
				);
				(NSURLSessionAuthChallengeDisposition::UseCredential, Some(credential))
			},
			_ => default,
		}
	}

	/// A navigation became `download`: saved while downloads are, else
	/// canceled.
	fn adopt(&self, download: &WKDownload) {
		let mut drive = self.ivars().drive.borrow_mut();
		if drive.downloads.is_none() {
			tracing::debug!(id = self.ivars().target.id(), "download canceled: downloads are off");
			// SAFETY: canceling a live download without resume data.
			unsafe { download.cancel(None) };
			return;
		}
		// SAFETY: WebKit holds download delegates weakly; the driver
		// outlives the view's downloads' reports.
		unsafe { download.setDelegate(Some(ProtocolObject::from_ref(self))) };
		drive.last_load += 1;
		// SAFETY: a plain property read.
		let url = unsafe { download.originalRequest() }
			.and_then(|r| r.URL())
			.and_then(|u| u.absoluteString())
			.map_or_default(|u| u.to_string());
		let id = drive.last_load;
		tracing::debug!(id = self.ivars().target.id(), download = id, "web view download adopted");
		drive
			.loads
			.push(Download { engine: download.retain(), id, url, path: None });
	}

	/// Where `download`, suggested `name`, is saved (reported as started).
	fn destination_for(&self, download: &WKDownload, name: &str) -> Option<PathBuf> {
		let mut drive = self.ivars().drive.borrow_mut();
		let dir = drive.downloads.clone()?;
		let path = unique_path(&dir, name);
		if let Err(e) = std::fs::create_dir_all(&dir) {
			tracing::warn!(
				id = self.ivars().target.id(),
				directory = %dir.display(),
				error = %e,
				"cannot create the downloads directory"
			);
			return None;
		}
		let load = drive
			.loads
			.iter_mut()
			.find(|l| std::ptr::eq(&*l.engine, download))?;
		load.path = Some(path.clone());
		tracing::debug!(
			id = self.ivars().target.id(),
			download = load.id,
			"web view download started"
		);
		let event = WebPageEvent::Download {
			id:    load.id,
			url:   load.url.clone(),
			path:  Some(path.clone()),
			state: DownloadState::Started,
		};
		drop(drive);
		self.page(event);
		Some(path)
	}

	/// `download` finished or failed: reported and forgotten.
	fn download_ended(&self, download: &WKDownload, state: DownloadState) {
		let mut drive = self.ivars().drive.borrow_mut();
		let Some(at) = drive
			.loads
			.iter()
			.position(|l| std::ptr::eq(&*l.engine, download))
		else {
			tracing::debug!(id = self.ivars().target.id(), "an unknown download ended");
			return;
		};
		let load = drive.loads.swap_remove(at);
		drop(drive);
		tracing::debug!(
			id = self.ivars().target.id(),
			download = load.id,
			failed = matches!(state, DownloadState::Failed(_)),
			"web view download ended"
		);
		self.page(WebPageEvent::Download { id: load.id, url: load.url, path: load.path, state });
	}

	/// [`WebCall::Allow`]: in force (answered) once its content rule list
	/// compiled; `None` lifts the limits at once.
	fn allow(
		&self,
		web: &WebView,
		hosts: Option<Vec<String>>,
		call: u64,
	) -> Option<Result<WebAnswer, String>> {
		// SAFETY: main-thread WebKit calls with valid arguments.
		let content = unsafe { web.configuration().userContentController() };
		let generation = {
			let mut drive = self.ivars().drive.borrow_mut();
			drive.allow_calls += 1;
			drive.allow_calls
		};
		let Some(hosts) = hosts else {
			let mut drive = self.ivars().drive.borrow_mut();
			drive.allow = None;
			if let Some(old) = drive.rules.take() {
				// SAFETY: removing a list this driver added.
				unsafe { content.removeContentRuleList(&old) };
			}
			return Some(Ok(WebAnswer::Done));
		};
		let (hosts, dir) = match AllowedHosts::new(hosts).and_then(|hosts| {
			web_scratch()
				.map(|dir| (hosts, dir))
				.map_err(|e| format!("allow: {e}"))
		}) {
			Ok(prepared) => prepared,
			Err(e) => return Some(Err(e)),
		};
		let Some(url) = NSURL::from_file_path(dir.path()) else {
			return Some(Err(String::from("allow: invalid content rule list directory")));
		};
		// SAFETY: a store at a directory of ours on the main thread.
		let Some(store) = (unsafe { WKContentRuleListStore::storeWithURL(Some(&url), self.mtm()) })
		else {
			return Some(Err(String::from("allow: no content rule list store")));
		};
		let rules = hosts.rules();
		let prepared = RefCell::new(Some((hosts, dir)));
		let this = Weak::from(self);
		let target = self.ivars().target.clone();
		let done = RcBlock::new(move |list: *mut WKContentRuleList, error: *mut NSError| {
			let Some((hosts, _dir)) = prepared.borrow_mut().take() else {
				return;
			};
			// SAFETY: WebKit hands a valid list or null, and an error or null.
			let (list, error) = unsafe { (list.as_ref(), error.as_ref()) };
			let result = match (list, this.load()) {
				(Some(list), Some(this)) => {
					let mut drive = this.ivars().drive.borrow_mut();
					if drive.allow_calls != generation {
						Err(String::from("allow: superseded by a newer call"))
					} else {
						drive.allow = Some(hosts);
						if let Some(old) = drive.rules.replace(list.retain()) {
							// SAFETY: removing a list this driver added.
							unsafe { content.removeContentRuleList(&old) };
						}
						// SAFETY: adding a compiled list backed by mapped data.
						unsafe { content.addContentRuleList(list) };
						Ok(WebAnswer::Done)
					}
				},
				(None, _) => Err(format!(
					"allow: {}",
					error.map_or_else(
						|| String::from("the rules did not compile"),
						|e| e.localizedDescription().to_string()
					)
				)),
				(Some(_), None) => Err(String::from("allow: the page is gone")),
			};
			if list.is_none() {
				tracing::warn!(code = error.map(|e| e.code()), "the content rule list did not compile");
			}
			target.report(WebViewEvent::Answer { call, result });
		});
		// SAFETY: WebKit copies the block and calls it on the main thread.
		unsafe {
			store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
				Some(&NSString::from_str(&format!("allow-{:016x}", fnv(&rules)))),
				Some(&NSString::from_str(&rules)),
				Some(&done),
			);
		}
		None
	}
}

/// Runs `function` with `args` (a JSON array) in `frame` and `world` of
/// `web`'s page, answered to `target` as call `call`.
fn eval(
	web: &WKWebView,
	function: &str,
	args: &str,
	world: &WKContentWorld,
	frame: Option<&WKFrameInfo>,
	target: Target,
	call: u64,
) {
	let body = eval_body(function);
	let key = NSString::from_str(ARGS);
	let value = NSString::from_str(args);
	let value: &AnyObject = &value;
	let arguments = NSDictionary::from_slices(&[&*key], &[value]);
	let done = RcBlock::new(move |result: *mut AnyObject, error: *mut NSError| {
		// SAFETY: WebKit hands a valid object or null, and an error or null.
		let (result, error) = unsafe { (result.as_ref(), error.as_ref()) };
		let text = result
			.and_then(|r| r.downcast_ref::<NSString>())
			.map(|t| t.to_string());
		let result = match (text, error) {
			(_, Some(error)) => {
				tracing::debug!(
					code = error.code(),
					domain = %error.domain(),
					"page script evaluation failed"
				);
				Err(js_error(error))
			},
			(Some(text), None) => tagged(&text),
			(None, None) => {
				tracing::debug!("page script evaluation gave no result");
				Err(String::from("eval: the page gave no result"))
			},
		};
		target.report(WebViewEvent::Answer { call, result });
	});
	// SAFETY: WebKit copies the block and calls it on the main thread.
	unsafe {
		web.callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
			&NSString::from_str(&body),
			Some(&arguments),
			frame,
			world,
			Some(&done),
		);
	}
}

/// Arguments of an [`unverified`] message.
trait Arguments {
	/// Sends `selector` with these arguments to `receiver`.
	///
	/// # Safety
	/// As [`unverified`].
	unsafe fn send<T, R>(self, receiver: &T, selector: objc2::runtime::Sel) -> R;
}

impl Arguments for () {
	unsafe fn send<T, R>(self, receiver: &T, selector: objc2::runtime::Sel) -> R {
		// SAFETY: `objc_msgSend` typed as the method (the caller's promise).
		unsafe {
			let send: unsafe extern "C-unwind" fn(&T, objc2::runtime::Sel) -> R =
				std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
			send(receiver, selector)
		}
	}
}

impl<A> Arguments for (A,) {
	unsafe fn send<T, R>(self, receiver: &T, selector: objc2::runtime::Sel) -> R {
		// SAFETY: `objc_msgSend` typed as the method (the caller's promise).
		unsafe {
			let send: unsafe extern "C-unwind" fn(&T, objc2::runtime::Sel, A) -> R =
				std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
			send(receiver, selector, self.0)
		}
	}
}

/// `[receiver selector…]` without objc2's message verification, which
/// neither sees methods an object forwards to another (`WebKit`'s wrapped
/// authentication challenge) nor knows `SecTrustRef`'s encoding.
///
/// # Safety
/// `receiver` must be an Objective-C object answering `selector`, which
/// takes `arguments` and returns an `R` (objects returned autoreleased).
unsafe fn unverified<T, A: Arguments, R>(
	receiver: &T,
	selector: objc2::runtime::Sel,
	arguments: A,
) -> R {
	// SAFETY: the caller's promise.
	unsafe { arguments.send(receiver, selector) }
}

/// A JavaScript error's message (`WebKit` puts the exception's in its user
/// info), else its description.
pub(super) fn js_error(error: &NSError) -> String {
	let info = error.userInfo();
	let message = info
		.objectForKey(&NSString::from_str("WKJavaScriptExceptionMessage"))
		.and_then(|m| m.downcast::<NSString>().ok())
		.map(|m| m.to_string());
	message.unwrap_or_else(|| error.localizedDescription().to_string())
}

/// The content world `world` names.
fn world(world: WebWorld, mtm: objc2::MainThreadMarker) -> Retained<WKContentWorld> {
	match world {
		// SAFETY: a class constructor on the main thread.
		WebWorld::Page => unsafe { WKContentWorld::pageWorld(mtm) },
		WebWorld::Isolated => isolated_world(mtm),
	}
}

/// The page world and the host's isolated world.
fn worlds(web: &WebView) -> [Retained<WKContentWorld>; 2] {
	let mtm = web.mtm();
	[world(WebWorld::Page, mtm), world(WebWorld::Isolated, mtm)]
}

/// The cookie store of `web`'s website data store.
fn cookie_store(web: &WKWebView) -> Retained<objc2_web_kit::WKHTTPCookieStore> {
	// SAFETY: plain property reads on the main thread.
	unsafe { web.configuration().websiteDataStore().httpCookieStore() }
}

/// `web`'s address.
fn address(web: &WKWebView) -> String {
	// SAFETY: a plain property read.
	unsafe { web.URL() }
		.and_then(|u| u.absoluteString())
		.map_or_default(|u| u.to_string())
}
