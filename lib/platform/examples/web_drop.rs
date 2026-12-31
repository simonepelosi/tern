//! Live macOS drag regression check, with a real window, web process and
//! pasteboard: `STENCIL_WEBKIT=system cargo run -p stencil-platform --features
//! webview --example web_drop`

#[cfg(not(target_os = "macos"))]
fn main() {
	panic!("web_drop requires macOS");
}

#[cfg(target_os = "macos")]
fn main() {
	mac::run();
}

#[cfg(target_os = "macos")]
mod mac {
	use std::{cell::Cell, time::Duration};

	use block2::{DynBlock, RcBlock};
	use dispatch2::{DispatchQueue, DispatchTime};
	use objc2::{
		ClassType as _, DefinedClass as _, MainThreadMarker, MainThreadOnly, Message as _,
		define_class, msg_send,
		rc::Retained,
		runtime::{AnyClass, AnyObject, ProtocolObject},
	};
	use objc2_app_kit::{
		NSApplication, NSDragOperation, NSDraggingFormation, NSFilePromiseReceiver, NSPasteboard,
		NSPasteboardItem, NSPasteboardTypeString, NSPasteboardTypeURL, NSView, NSWindow,
	};
	use objc2_foundation::{NSArray, NSDictionary, NSError, NSObject, NSPoint, NSString, NSURL};
	use objc2_web_kit::WKWebView;
	use stencil_platform::{
		App, DropOp, Event, FrameTime, Host, Rect, Size, WebNeeds, WebStore, WebViewEvent,
		WebViewLook, WindowOptions,
	};

	const PAGE: &str = "https://example.invalid/mail";
	const HTML: &str = r#"<body onload="document.title='ready'" onhashchange="document.title=location.hash">
		<input style="position:fixed;top:0;left:0;width:345px;height:80px" oninput="document.title=this.value">"#;

	// Supply only the external drag source. The destination, its hit testing and
	// the asynchronous decision to edit, navigate or refuse are all WebKit's.
	struct Source {
		board:     Retained<NSPasteboard>,
		window:    Retained<NSWindow>,
		point:     NSPoint,
		valid:     Cell<isize>,
		formation: Cell<NSDraggingFormation>,
	}

	define_class!(
		// SAFETY: NSObject has no additional subclass requirements.
		#[unsafe(super(NSObject))]
		#[thread_kind = MainThreadOnly]
		#[ivars = Source]
		struct Drag;

		// SAFETY: these selectors have the NSDraggingInfo signatures.
		impl Drag {
			#[unsafe(method(draggingSource))]
			fn source(&self) -> *mut AnyObject { std::ptr::null_mut() }
			#[unsafe(method(draggingSourceOperationMask))]
			fn mask(&self) -> NSDragOperation { NSDragOperation::Copy | NSDragOperation::Link }
			#[unsafe(method_id(draggingPasteboard))]
			fn board(&self) -> Retained<NSPasteboard> { self.ivars().board.clone() }
			#[unsafe(method_id(draggingDestinationWindow))]
			fn window(&self) -> Retained<NSWindow> { self.ivars().window.clone() }
			#[unsafe(method(draggingLocation))]
			fn location(&self) -> NSPoint { self.ivars().point }
			#[unsafe(method(numberOfValidItemsForDrop))]
			fn valid(&self) -> isize { self.ivars().valid.get() }
			#[unsafe(method(setNumberOfValidItemsForDrop:))]
			fn set_valid(&self, n: isize) { self.ivars().valid.set(n); }
			#[unsafe(method(draggingFormation))]
			fn formation(&self) -> NSDraggingFormation { self.ivars().formation.get() }
			#[unsafe(method(setDraggingFormation:))]
			fn set_formation(&self, formation: NSDraggingFormation) { self.ivars().formation.set(formation); }
			#[unsafe(method(enumerateDraggingItemsWithOptions:forView:classes:searchOptions:usingBlock:))]
			fn promises(&self, _options: usize, _view: Option<&NSView>, classes: &NSArray<AnyClass>, _search: &NSDictionary, _visit: &DynBlock<dyn Fn()>) {
				// SAFETY: NSArray accepts a class object. No promised files in this drag.
				let files: bool = unsafe { msg_send![classes, containsObject: NSFilePromiseReceiver::class()] };
				assert!(files);
			}
		}
	);

	thread_local! {
		static BOARD: Retained<NSPasteboard> = NSPasteboard::pasteboardWithUniqueName();
	}

	fn enter(view: &NSView, y: f64, link: bool) -> Retained<Drag> {
		let board = BOARD.with(Clone::clone);
		board.clearContents();
		let item = NSPasteboardItem::new();
		// SAFETY: immutable AppKit pasteboard type constants.
		let (text, url) = unsafe { (NSPasteboardTypeString, NSPasteboardTypeURL) };
		if link {
			assert!(item.setString_forType(&NSString::from_str(&format!("{PAGE}#link")), url));
		}
		let label = if link { "Open this" } else { "Message subject" };
		assert!(item.setString_forType(&NSString::from_str(label), text));
		assert!(
			board.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(item)]))
		);
		let drag = view.mtm().alloc::<Drag>().set_ivars(Source {
			board,
			window: view.window().unwrap(),
			point: view.convertPoint_toView(NSPoint::new(140., y), None),
			valid: Cell::new(1),
			formation: Cell::new(NSDraggingFormation::None),
		});
		// SAFETY: NSObject initialization, then the destination's NSDraggingInfo
		// entry point.
		unsafe {
			let drag: Retained<Drag> = msg_send![super(drag), init];
			let op: NSDragOperation = msg_send![view, draggingEntered: &*drag];
			assert_ne!(op, NSDragOperation::None);
			drag
		}
	}

	fn release(view: &NSView, drag: &Drag) -> bool {
		// SAFETY: AppKit's release sequence, using the same sender as
		// draggingEntered:.
		unsafe {
			let ready: bool = msg_send![view, prepareForDragOperation: drag];
			assert!(ready);
			let accepted: bool = msg_send![view, performDragOperation: drag];
			if accepted {
				let () = msg_send![view, concludeDragOperation: drag];
			}
			accepted
		}
	}

	fn web() -> Retained<WKWebView> {
		fn find(view: &NSView) -> Option<Retained<WKWebView>> {
			if let Some(web) = view.downcast_ref::<WKWebView>() {
				return Some(web.retain());
			}
			view.subviews().iter().find_map(|child| find(&child))
		}
		let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
		app.windows()
			.iter()
			.filter_map(|w| w.contentView())
			.find_map(|v| find(&v))
			.unwrap()
	}

	fn hover_page(link: bool) {
		let page = web();
		let drag = enter(&page, 170., link);
		// A round trip to the web process orders the query after it saw the drag.
		let done = RcBlock::new(move |_: *mut AnyObject, error: *mut NSError| {
			assert!(error.is_null());
			let page = web();
			// SAFETY: update the drag on the destination that received it.
			let op: NSDragOperation = unsafe { msg_send![&*page, draggingUpdated: &*drag] };
			if link {
				assert_ne!(op, NSDragOperation::None, "the page accepts a link");
				assert!(release(&page, &drag));
			} else {
				assert_eq!(op, NSDragOperation::None, "no accepted cursor for a subject");
				// SAFETY: end this refused drag before starting the link drag.
				let () = unsafe { msg_send![&*page, draggingExited: &*drag] };
				hover_page(true);
			}
		});
		// SAFETY: valid script and main-thread completion block.
		unsafe { page.evaluateJavaScript_completionHandler(&NSString::from_str("0"), Some(&done)) };
	}

	struct Fixture {
		inserted: bool,
		rejected: bool,
	}
	impl App for Fixture {
		fn attached(&mut self, host: &mut Host) {
			let rect = Rect::new(0., 0., 400., 260.);
			let id =
				host.create_webview("about:blank", rect, WebStore::Private, None, WebNeeds::Basic);
			host.place_webview(
				id,
				rect,
				Some(&WebViewLook { size: Size::new(400., 260.), ..Default::default() }),
			);
			host.set_webview_visible(id, true);
			DispatchQueue::main().exec_async(|| {
				let base = NSURL::URLWithString(&NSString::from_str(PAGE)).unwrap();
				// SAFETY: static local test page; the link changes only its
				// fragment.
				let _ = unsafe { web().loadHTMLString_baseURL(&NSString::from_str(HTML), Some(&base)) };
			});
		}

		fn resized(&mut self, _: &mut Host, _: Size, _: f64) {}

		fn frame(&mut self, _: &mut Host, _: FrameTime) {}

		fn event(&mut self, host: &mut Host, event: Event) -> bool {
			match event {
				Event::DragEnter { .. } | Event::DragOver { .. } => {
					host.set_drop_operation(Some(DropOp::Copy))
				},
				Event::Drop { data, .. } => {
					assert_eq!(data.text.as_deref(), Some("Message subject"), "link escaped WebKit");
					self.rejected = true;
					return false;
				},
				Event::WebView { event: WebViewEvent::Title(title), .. } => match title.as_str() {
					"ready" => DispatchQueue::main().exec_async(|| {
						let page = web();
						let link = enter(&page, 45., true);
						// No draggingUpdated: and no turn of the run loop before
						// release.
						assert!(release(&page, &link));
					}),
					"Open this" => {
						self.inserted = true;
						DispatchQueue::main().exec_async(|| {
							let root = web().window().unwrap().contentView().unwrap();
							let subject = enter(&root, 170., false);
							assert!(!release(&root, &subject), "the app rejected the actual data");
							hover_page(false);
						});
					},
					"#link" => {
						assert!(self.inserted, "the input must receive the label before navigation");
						assert!(self.rejected);
						// SAFETY: the private pasteboard is no longer in use.
						let () = BOARD.with(|board| unsafe { msg_send![&**board, releaseGlobally] });
						std::process::exit(0);
					},
					_ => return false,
				},
				_ => return false,
			}
			true
		}
	}

	pub fn run() {
		let timeout = DispatchTime::try_from(Duration::from_secs(12)).unwrap();
		DispatchQueue::main()
			.after(timeout, || std::process::exit(1))
			.unwrap();
		stencil_platform::run(
			WindowOptions { size: Size::new(400., 260.), ..Default::default() },
			Fixture { inserted: false, rejected: false },
		)
	}
}
