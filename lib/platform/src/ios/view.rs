//! `StencilView`: the app's view. A `UIView` whose layer is the
//! `CAMetalLayer` the app renders into; it owns the display link, the
//! redraw timer, touch, Apple Pencil and hardware-key translation, the
//! text-input document the software keyboard (its autocorrection, in inputs
//! taking prose, dictation and its space bar's trackpad included), IMEs and
//! Apple Pencil's handwriting (Scribble) edit (`UITextInput` over a
//! [`Document`]), the row of keys above the keyboard, and it dispatches
//! everything to the [`App`].
//!
//! The view normally stays first responder for hardware keys. Its
//! software keyboard shows only while a field is focused and the user
//! tapped since with a finger, or with Apple Pencil while the system expects
//! no handwriting (an empty `inputView` hides it otherwise): a pan or a long
//! press brings none, except the text interaction's long press inside the
//! focused field, which places the caret.
//!
//! Being a `UITextInput`, the whole view would be one field to Scribble,
//! which would then take every Apple Pencil stroke for writing. Its
//! `UIScribbleInteraction` lets writing start only inside the focused field,
//! and its `UIIndirectScribbleInteraction` asks the app for the other text
//! fields under the pencil ([`Event::FindTextFields`]) and focuses the one
//! the user writes in ([`Event::FocusTextField`]); anywhere else the pencil
//! is a pointer.
//!
//! While a field is focused, a `UITextInteraction` over the document draws
//! `UIKit`'s caret, selection, handles and loupe for it and takes the
//! touches that tap, long-press or drag them inside the field's box: the
//! touches it takes reach the app as canceled pointers, and its edit menu
//! offers what the document allows. Taps elsewhere, those on what the app
//! shows over the field ([`Event::TouchTextField`]) and pans everywhere stay
//! the app's.
//!
//! Apple Pencil hovering over the view (iPadOS 16.1+ on iPads that sense
//! it) is that pen pointer moving unpressed, through a
//! `UIHoverGestureRecognizer`; trackpad and mouse hovers it also sees are
//! not delivered.

use std::{
	cell::{Cell, OnceCell, RefCell},
	sync::{Arc, atomic::AtomicBool},
};

use block2::DynBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::{
	ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
	rc::{Allocated, Retained, Weak},
	runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, Sel},
	sel,
};
use objc2_core_foundation::{CGFloat, CGPoint, CGRect};
use objc2_foundation::{
	NSArray, NSNotification, NSNotificationCenter, NSNumber, NSRange, NSRunLoop,
	NSRunLoopCommonModes, NSSet, NSString, NSTimer,
};
use objc2_quartz_core::{CACurrentMediaTime, CADisplayLink, CAFrameRateRange, CAMetalLayer};
use stencil_input::Held;

use super::{
	clipboard,
	document::{Changes, Document, Lift},
	gesture::{self, Fingers, Touch},
	host::Host,
	keyrow::{KeyRowView, RowKey},
	keys::{self, Stroke},
	menu as popup,
	text::{self, SelectionRect, TextPosition, TextRange},
	uikit::{
		self, UIAccessibilityIsReduceMotionEnabled,
		UIAccessibilityReduceMotionStatusDidChangeNotification,
		UIIndirectScribbleInteractionDelegate, UIKey, UIKeyInput, UIPencilInteractionDelegate,
		UIPress, UIResponder, UIScribbleInteractionDelegate, UITextInput, UITextInputTraits,
		UITextInteractionDelegate, UITextPosition, UITextRange, UITextSelectionRect, UITouch, UIView,
	},
};
use crate::{
	App, Code, DRect, DSize, DVec2, EditCommand, EditMenu, Event, FrameTime, Key, Keymap, Modifiers,
	PencilAction, PencilGesture, Pointer, PointerSample, PointerType, ScrollPhase, TextFieldFrame,
	TextInput, Vec2,
	conventions::{self, Binding},
	drawables::MetalLayer,
	menu::{self, Entry},
};

/// The app together with the host handle it is called with.
pub struct Client {
	/// The application.
	app:  Box<dyn App>,
	/// The handle passed to every callback.
	host: Host,
}

/// Work that arrived while the app was already being called (re-entrancy).
enum Queued {
	/// An event to deliver.
	Event(Event),
	/// A resize (+ synchronous frame) to run.
	Resize,
	/// A controller placement requested by app sync.
	Place(CGRect),
	/// A [`Proxy::wake`](crate::Proxy::wake) to deliver.
	Wake,
}

/// Where a UIKit touch callback other than `touchesMoved:withEvent:` is in
/// the touch's life.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
	/// `touchesBegan:withEvent:`.
	Began,
	/// `touchesEnded:withEvent:`.
	Ended,
	/// `touchesCancelled:withEvent:`.
	Canceled,
}

/// Instance variables of [`StencilView`].
pub struct ViewIvars {
	/// The app and host; `None` before attach and while a callback runs.
	client: RefCell<Option<Client>>,
	/// `attach` ran and `detach` did not; before that events are dropped.
	attached: Cell<bool>,
	/// Events, resizes and wakes that arrived re-entrantly.
	queued: RefCell<Vec<Queued>>,
	/// A [`Proxy::wake`](crate::Proxy::wake) waits on the main queue; shared
	/// by every proxy of the view so later wakes ride on it.
	wake_queued: Arc<AtomicBool>,
	/// The vsync clock; paused while no frame is requested.
	link: RefCell<Option<Retained<CADisplayLink>>>,
	/// User frame ceiling.
	frame_gate: crate::FrameGate,
	/// Ambient display rate cap while quiet (`Host::set_frame_rate`).
	frame_rate: Cell<Option<f64>>,
	/// Full refresh rate of the screen the display link follows.
	screen_hz: Cell<f64>,
	/// The scene is in the background: no display-link ticks or frame timers
	/// run.
	backgrounded: Cell<bool>,
	/// The app asked for another frame.
	frame_requested: Cell<bool>,
	/// Target of the update waiting for this layer's drawable, if any.
	drawable_target: Cell<Option<f64>>,
	/// Pending `request_frame_after` timer.
	timer: RefCell<Option<Retained<NSTimer>>>,
	/// `CACurrentMediaTime` at which `timer` fires.
	timer_deadline: Cell<f64>,
	/// The hardware key the app took that is still held: its HID usage, its
	/// key-down and the timer repeating it ([`Self::start_repeat`]).
	held_key: RefCell<Option<(isize, Event, Retained<NSTimer>)>>,
	/// Ticks of the held key's timer so far ([`KEY_REPEAT_DELAY`]).
	held_ticks: Cell<u32>,
	/// The size, scale and overscan last reported through `resized`.
	reported: Cell<Option<(DSize, f64, f64)>>,
	/// How much of the view's right side is overscan
	/// ([`StencilView::set_overscan`]).
	overscan: Cell<CGFloat>,
	/// The frame of a size change is running ([`StencilView::notify_resize`]).
	resizing: Cell<bool>,
	/// What the input system reads and edits: the focused field and the
	/// IME's marked text. Text input is on while it has the app's input.
	document: RefCell<Document>,
	/// The input system is editing the document (one of its calls is being
	/// dispatched): the app's reports meanwhile tell it nothing new.
	editing: Cell<bool>,
	/// The app's last answer to [`Event::FindTextFields`]: the fields Apple
	/// Pencil may write into.
	text_fields: RefCell<Vec<TextFieldFrame>>,
	/// Input methods compose in the focused text field (`set_ime`).
	ime: Cell<bool>,
	/// The software keyboard is wanted (a field is focused and the user
	/// tapped since).
	keyboard: Cell<bool>,
	/// The marked-text style UIKit set.
	marked_style: RefCell<Option<Retained<AnyObject>>>,
	/// The input system's delegate (`inputDelegate`, weak).
	input_delegate: RefCell<Option<Weak<AnyObject>>>,
	/// `UITextInputStringTokenizer` over the document.
	tokenizer: OnceCell<Retained<AnyObject>>,
	/// An empty `inputView`: no software keyboard.
	no_keyboard: OnceCell<Retained<UIView>>,
	/// The system's leading and trailing groups of the shortcuts bar
	/// (`inputAssistantItem`), put back while the keyboard shows.
	shortcuts: OnceCell<[Retained<AnyObject>; 2]>,
	/// Last reported dark appearance.
	dark: Cell<bool>,
	/// Last reported Reduce Motion setting.
	reduce_motion: Cell<bool>,
	/// Last reported reduced-transparency setting.
	#[cfg(feature = "reduce-transparency")]
	reduce_transparency: Cell<bool>,
	/// Last reported higher-contrast setting.
	increase_contrast: Cell<bool>,
	/// Last reported Differentiate Without Color setting.
	differentiate_without_color: Cell<bool>,
	/// The fingers on the view.
	fingers: RefCell<Fingers>,
	/// The `UIHoverGestureRecognizer` following Apple Pencil's hover (none
	/// before iPadOS 16.1).
	hover: OnceCell<Retained<AnyObject>>,
	/// Apple Pencil hover moves were delivered and their
	/// [`Event::PointerLeave`] was not.
	pencil_hover: Cell<bool>,
	/// The key row's Control is held for the next key.
	control: Cell<bool>,
	/// The right Option key is down.
	right_alt: Cell<bool>,
	/// When the touch (or coalesced sample, or Apple Pencil gesture) being
	/// delivered happened (`timestamp`).
	event_time: Cell<Option<f64>>,
	/// The predicted samples of the pen move being delivered.
	predicted: RefCell<Vec<PointerSample>>,
	/// The row above the software keyboard.
	key_row: RefCell<Option<Retained<KeyRowView>>>,
	/// The window menu, resolved: its accelerators apply to hardware keys.
	menu: RefCell<Vec<Entry>>,
	/// The `UIEditMenuInteraction` showing the app's edit menu
	/// ([`StencilView::show_edit_menu`]), made the first time one shows.
	edit_menu: OnceCell<Retained<AnyObject>>,
	/// The edit menu the app asked for, while it shows: the edit actions the
	/// view performs are the ones it offers.
	edit_items: Cell<Option<EditMenu>>,
	/// What the last edit menu points at, view points.
	edit_rect: Cell<DRect>,
	/// The `UITextInteraction` over the focused field and the field's id,
	/// while a field is focused ([`StencilView::sync_text_interaction`]).
	text_interaction: RefCell<Option<(Retained<AnyObject>, u64)>>,
	/// The `UITextLoupeSession` the app's loupe shows in
	/// ([`StencilView::show_loupe`]), while it shows.
	loupe: RefCell<Option<Retained<AnyObject>>>,
}

define_class!(
	// SAFETY:
	// - UIView may be subclassed; it is main-thread-only, declared below.
	// - `StencilView` does not implement `Drop`.
	#[unsafe(super(UIView, UIResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = ViewIvars]
	pub struct StencilView;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for StencilView {}

	// SAFETY: every method signature matches the UIKit declaration of its
	// selector (or is a private selector only used as a target/action here).
	impl StencilView {
		#[unsafe(method(layerClass))]
		fn layer_class() -> &'static AnyClass {
			MetalLayer::class()
		}

		#[unsafe(method(canBecomeFirstResponder))]
		fn can_become_first_responder(&self) -> bool {
			true
		}

		#[unsafe(method(layoutSubviews))]
		fn layout_subviews(&self) {
			// SAFETY: forwarding the same selector to UIView.
			let _: () = unsafe { msg_send![super(self), layoutSubviews] };
			self.notify_resize();
		}

		#[unsafe(method(didMoveToWindow))]
		fn did_move_to_window(&self) {
			// SAFETY: forwarding the same selector to UIView.
			let _: () = unsafe { msg_send![super(self), didMoveToWindow] };
			if let Some(link) = self.ivars().link.borrow().as_ref() {
				self.apply_frame_limit(link);
			}
			self.update_scale();
			// SAFETY: `becomeFirstResponder` takes nothing and returns a BOOL.
			let _: bool = unsafe { msg_send![self, becomeFirstResponder] };
		}

		#[unsafe(method(traitCollectionDidChange:))]
		fn trait_collection_did_change(&self, previous: Option<&AnyObject>) {
			// SAFETY: forwarding the same selector and argument to UIView.
			let _: () = unsafe { msg_send![super(self), traitCollectionDidChange: previous] };
			self.update_scale();
			self.appearance_changed();
		}

		#[unsafe(method(touchesBegan:withEvent:))]
		fn touches_began(&self, touches: &NSSet<UITouch>, _event: Option<&AnyObject>) {
			self.touches(touches, Phase::Began);
		}

		#[unsafe(method(touchesMoved:withEvent:))]
		fn touches_moved(&self, touches: &NSSet<UITouch>, event: Option<&AnyObject>) {
			self.moves(touches, event);
		}

		#[unsafe(method(touchesEnded:withEvent:))]
		fn touches_ended(&self, touches: &NSSet<UITouch>, _event: Option<&AnyObject>) {
			self.touches(touches, Phase::Ended);
		}

		#[unsafe(method(touchesCancelled:withEvent:))]
		fn touches_canceled(&self, touches: &NSSet<UITouch>, _event: Option<&AnyObject>) {
			self.touches(touches, Phase::Canceled);
		}

		#[unsafe(method(stencilHover:))]
		fn hover_changed(&self, recognizer: &AnyObject) {
			self.pencil_hover(recognizer);
		}

		#[unsafe(method(stencilScroll:))]
		fn scroll_changed(&self, recognizer: &AnyObject) {
			self.wheel_scroll(recognizer);
		}

		#[unsafe(method(pencilInteractionDidTap:))]
		fn pencil_interaction_did_tap(&self, _interaction: &AnyObject) {
			self.pencil_double_tap();
		}

		#[unsafe(method(pencilInteraction:didReceiveTap:))]
		fn pencil_interaction_did_receive_tap(&self, _interaction: &AnyObject, tap: &AnyObject) {
			self.pencil_tap(tap);
		}

		#[unsafe(method(pencilInteraction:didReceiveSqueeze:))]
		fn pencil_interaction_did_receive_squeeze(
			&self,
			_interaction: &AnyObject,
			squeeze: &AnyObject,
		) {
			self.pencil_squeeze(squeeze);
		}

		#[unsafe(method(pressesBegan:withEvent:))]
		fn presses_began(&self, presses: &NSSet<UIPress>, event: Option<&AnyObject>) {
			let unhandled = self.presses(presses, true);
			if !unhandled.is_empty() {
				let rest = NSSet::from_retained_slice(&unhandled);
				// SAFETY: forwarding the same selector to UIView with the presses
				// the app did not take.
				let _: () = unsafe { msg_send![super(self), pressesBegan: &*rest, withEvent: event] };
			}
		}

		#[unsafe(method(pressesEnded:withEvent:))]
		fn presses_ended(&self, presses: &NSSet<UIPress>, event: Option<&AnyObject>) {
			let unhandled = self.presses(presses, false);
			if !unhandled.is_empty() {
				let rest = NSSet::from_retained_slice(&unhandled);
				// SAFETY: as in `pressesBegan:withEvent:`.
				let _: () = unsafe { msg_send![super(self), pressesEnded: &*rest, withEvent: event] };
			}
		}

		#[unsafe(method(pressesCancelled:withEvent:))]
		fn presses_canceled(&self, presses: &NSSet<UIPress>, event: Option<&AnyObject>) {
			let unhandled = self.presses(presses, false);
			if !unhandled.is_empty() {
				let rest = NSSet::from_retained_slice(&unhandled);
				// SAFETY: as in `pressesBegan:withEvent:`.
				let _: () =
					unsafe { msg_send![super(self), pressesCancelled: &*rest, withEvent: event] };
			}
		}

		#[unsafe(method_id(inputView))]
		fn input_view(&self) -> Option<Retained<UIView>> {
			self.keyboard_input_view()
		}

		#[unsafe(method_id(inputAccessoryView))]
		fn input_accessory_view(&self) -> Option<Retained<UIView>> {
			self.keyboard_accessory_view()
		}

		#[unsafe(method(canPerformAction:withSender:))]
		fn can_perform_action(&self, action: Sel, sender: Option<&AnyObject>) -> bool {
			// No early `return`: `define_class!` turns a `bool` result into `Bool`
			// around the body, so a `return false` would skip the conversion.
			let iv = self.ivars();
			match iv.edit_items.get() {
				Some(menu) => edit_action(action).is_some_and(|command| offers(&menu, command)),
				None if iv.text_interaction.borrow().is_some() => self.field_performs(action, sender),
				None => edit_action(action).is_some(),
			}
		}

		#[unsafe(method(editMenuInteraction:targetRectForConfiguration:))]
		fn edit_menu_target_rect(
			&self,
			_interaction: &AnyObject,
			_configuration: &AnyObject,
		) -> CGRect {
			cg(self.ivars().edit_rect.get())
		}

		#[unsafe(method(editMenuInteraction:willDismissMenuForConfiguration:animator:))]
		fn edit_menu_will_dismiss(
			&self,
			_interaction: &AnyObject,
			_configuration: &AnyObject,
			_animator: &AnyObject,
		) {
			self.ivars().edit_items.set(None);
		}

		#[unsafe(method(copy:))]
		fn menu_copy(&self, _sender: Option<&AnyObject>) {
			self.dispatch(Event::Command(EditCommand::Copy));
		}

		#[unsafe(method(cut:))]
		fn menu_cut(&self, _sender: Option<&AnyObject>) {
			self.dispatch(Event::Command(EditCommand::Cut));
		}

		#[unsafe(method(paste:))]
		fn menu_paste(&self, _sender: Option<&AnyObject>) {
			self.dispatch(Event::Command(EditCommand::Paste));
		}

		#[unsafe(method(selectAll:))]
		fn menu_select_all(&self, _sender: Option<&AnyObject>) {
			self.dispatch(Event::Command(EditCommand::SelectAll));
		}

		#[unsafe(method(select:))]
		fn menu_select(&self, _sender: Option<&AnyObject>) {
			self.select_word();
		}

		#[unsafe(method(stencilDisplayTick:))]
		fn display_tick(&self, link: &CADisplayLink) {
			self.tick(link);
		}

		#[unsafe(method(stencilKeyRepeat:))]
		fn key_repeat(&self, timer: &NSTimer) {
			let event = self.ivars().held_key.borrow().as_ref().and_then(|(_, event, ours)| {
				std::ptr::eq(&**ours, timer).then(|| event.clone())
			});
			match event {
				Some(event) => {
					let ticks = self.ivars().held_ticks.get() + 1;
					self.ivars().held_ticks.set(ticks);
					if ticks > KEY_REPEAT_DELAY {
						self.dispatch(event);
					}
				},
				// A stale timer: stop it.
				None => timer.invalidate(),
			}
		}

		#[unsafe(method(stencilTimerFired:))]
		fn timer_fired(&self, timer: &NSTimer) {
			let iv = self.ivars();
			let current = iv.timer.borrow().as_ref().is_some_and(|ours| std::ptr::eq(&**ours, timer));
			if current {
				iv.timer.replace(None);
				iv.timer_deadline.set(0.0);
				self.request_frame();
			}
		}

		// `UITextInputTraits`' iOS 17 property, outside the protocol block
		// (older systems' protocol lacks it): no predictions drawn inline
		// (as marked text, which the app would take for a composition), the
		// keyboard's suggestion bar offers them.
		#[unsafe(method(inlinePredictionType))]
		fn inline_prediction_type(&self) -> isize {
			uikit::TRAIT_NO
		}

		#[unsafe(method(stencilReduceMotionChanged:))]
		fn reduce_motion_changed(&self, _notification: &NSNotification) {
			let iv = self.ivars();
			let settings: &[(&Cell<bool>, bool, fn(bool) -> Event)] = &[
				(&iv.reduce_motion, UIAccessibilityIsReduceMotionEnabled().as_bool(), Event::ReduceMotion),
				#[cfg(feature = "reduce-transparency")]
				(&iv.reduce_transparency, uikit::UIAccessibilityIsReduceTransparencyEnabled().as_bool(), Event::ReduceTransparency),
				(&iv.increase_contrast, uikit::UIAccessibilityDarkerSystemColorsEnabled().as_bool(), Event::IncreaseContrast),
				(&iv.differentiate_without_color, uikit::UIAccessibilityShouldDifferentiateWithoutColor().as_bool(), Event::DifferentiateWithoutColor),
			];
			for &(previous, on, event) in settings {
				if previous.replace(on) != on {
					self.dispatch(event(on));
				}
			}
		}
	}

	// SAFETY: every `UIPencilInteractionDelegate` method is optional. The
	// view implements its ones in the block above: the iOS 17.5 ones are not
	// in older systems' protocol, which `define_class!` checks against.
	unsafe impl UIPencilInteractionDelegate for StencilView {}

	// SAFETY: the getters match `UITextInputTraits`' property types.
	unsafe impl UITextInputTraits for StencilView {
		#[unsafe(method(autocorrectionType))]
		fn autocorrection_type(&self) -> isize {
			self.prose_trait()
		}

		#[unsafe(method(autocapitalizationType))]
		fn autocapitalization_type(&self) -> isize {
			uikit::AUTOCAPITALIZATION_NONE
		}

		#[unsafe(method(spellCheckingType))]
		fn spell_checking_type(&self) -> isize {
			self.prose_trait()
		}

		#[unsafe(method(smartQuotesType))]
		fn smart_quotes_type(&self) -> isize {
			uikit::TRAIT_NO
		}

		#[unsafe(method(smartDashesType))]
		fn smart_dashes_type(&self) -> isize {
			uikit::TRAIT_NO
		}

		#[unsafe(method(smartInsertDeleteType))]
		fn smart_insert_delete_type(&self) -> isize {
			uikit::TRAIT_NO
		}

		#[unsafe(method(isSecureTextEntry))]
		fn is_secure_text_entry(&self) -> bool {
			self.ivars().document.borrow().secret()
		}

		#[unsafe(method(keyboardType))]
		fn keyboard_type(&self) -> isize {
			if self.ivars().ime.get() {
				uikit::KEYBOARD_TYPE_DEFAULT
			} else {
				uikit::KEYBOARD_TYPE_ASCII
			}
		}

		#[unsafe(method(keyboardAppearance))]
		fn keyboard_appearance(&self) -> isize {
			if self.ivars().dark.get() {
				uikit::KEYBOARD_APPEARANCE_DARK
			} else {
				uikit::KEYBOARD_APPEARANCE_LIGHT
			}
		}
	}

	// SAFETY: the signatures match `UIKeyInput`.
	unsafe impl UIKeyInput for StencilView {
		#[unsafe(method(hasText))]
		fn has_text(&self) -> bool {
			self.ivars().document.borrow().is_on()
		}

		#[unsafe(method(insertText:))]
		fn insert_text(&self, text: &NSString) {
			self.edit(|| self.commit_text(text.to_string()));
		}

		#[unsafe(method(deleteBackward))]
		fn delete_backward(&self) {
			if !self.ivars().document.borrow().is_composing() {
				self.ivars().document.borrow_mut().delete_typed();
				self.edit(|| self.tap_key(Key::Backspace, Held::default()));
			}
		}
	}

	// SAFETY: the signatures match `UITextInput`; positions and ranges are
	// the `TextPosition` / `TextRange` this view hands out.
	unsafe impl UITextInput for StencilView {
		#[unsafe(method_id(textInRange:))]
		fn text_in_range(&self, range: &UITextRange) -> Option<Retained<NSString>> {
			self.text_in(range)
		}

		#[unsafe(method(replaceRange:withText:))]
		fn replace_range(&self, range: &UITextRange, text: &NSString) {
			self.replace_text(range, text.to_string());
		}

		#[unsafe(method_id(selectedTextRange))]
		fn selected_text_range(&self) -> Option<Retained<UITextRange>> {
			let document = self.ivars().document.borrow();
			let (start, end) = document.selection();
			Some(Retained::into_super(TextRange::new(start, end, document.revision())))
		}

		#[unsafe(method(setSelectedTextRange:))]
		fn set_selected_text_range(&self, range: Option<&UITextRange>) {
			if let Some(span) = text::span_of(range) {
				self.select_text(span.start, span.end);
			}
		}

		#[unsafe(method_id(markedTextRange))]
		fn marked_text_range(&self) -> Option<Retained<UITextRange>> {
			let document = self.ivars().document.borrow();
			let revision = document.revision();
			document
				.marked_range()
				.map(|(start, end)| Retained::into_super(TextRange::new(start, end, revision)))
		}

		#[unsafe(method_id(markedTextStyle))]
		fn marked_text_style(&self) -> Option<Retained<AnyObject>> {
			self.ivars().marked_style.borrow().clone()
		}

		#[unsafe(method(setMarkedTextStyle:))]
		fn set_marked_text_style(&self, style: Option<&AnyObject>) {
			self.ivars().marked_style.replace(style.map(Message::retain));
		}

		#[unsafe(method(setMarkedText:selectedRange:))]
		fn set_marked_text(&self, marked: Option<&NSString>, selected: NSRange) {
			self.compose(marked.map_or_default(NSString::to_string), selected);
		}

		#[unsafe(method(unmarkText))]
		fn unmark_text(&self) {
			let text = self.ivars().document.borrow_mut().take_marked();
			if !text.is_empty() {
				self.ivars().document.borrow_mut().typed(&text);
				self.edit(|| {
					self.dispatch(Event::Preedit { text: String::new(), cursor: None });
					self.dispatch(Event::Text(text));
				});
			}
		}

		#[unsafe(method_id(beginningOfDocument))]
		fn beginning_of_document(&self) -> Retained<UITextPosition> {
			let revision = self.ivars().document.borrow().revision();
			Retained::into_super(TextPosition::new(0, revision))
		}

		#[unsafe(method_id(endOfDocument))]
		fn end_of_document(&self) -> Retained<UITextPosition> {
			let document = self.ivars().document.borrow();
			Retained::into_super(TextPosition::new(document.end(), document.revision()))
		}

		#[unsafe(method_id(textRangeFromPosition:toPosition:))]
		fn text_range_from_position(
			&self,
			from: &UITextPosition,
			to: &UITextPosition,
		) -> Option<Retained<UITextRange>> {
			range_between(from, to)
		}

		#[unsafe(method_id(positionFromPosition:offset:))]
		fn position_from_position(
			&self,
			position: &UITextPosition,
			offset: isize,
		) -> Option<Retained<UITextPosition>> {
			self.moved_position(position, offset)
		}

		#[unsafe(method_id(positionFromPosition:inDirection:offset:))]
		fn position_from_position_in_direction(
			&self,
			position: &UITextPosition,
			direction: isize,
			offset: isize,
		) -> Option<Retained<UITextPosition>> {
			let offset = match direction {
				uikit::LAYOUT_DIRECTION_LEFT | uikit::LAYOUT_DIRECTION_UP => -offset,
				_ => offset,
			};
			self.moved_position(position, offset)
		}

		#[unsafe(method(comparePosition:toPosition:))]
		fn compare_position(&self, position: &UITextPosition, other: &UITextPosition) -> isize {
			let (a, b) = (text::offset_of(Some(position)), text::offset_of(Some(other)));
			match a.cmp(&b) {
				std::cmp::Ordering::Less => -1,
				std::cmp::Ordering::Equal => 0,
				std::cmp::Ordering::Greater => 1,
			}
		}

		#[unsafe(method(offsetFromPosition:toPosition:))]
		fn offset_from_position(&self, from: &UITextPosition, to: &UITextPosition) -> isize {
			let (from, to) = (text::offset_of(Some(from)), text::offset_of(Some(to)));
			let signed = |v: usize| isize::try_from(v).unwrap_or(isize::MAX);
			to.zip(from).map_or_default(|(to, from)| signed(to) - signed(from))
		}

		#[unsafe(method_id(inputDelegate))]
		fn input_delegate(&self) -> Option<Retained<AnyObject>> {
			self.ivars().input_delegate.borrow().as_ref().and_then(Weak::load)
		}

		#[unsafe(method(setInputDelegate:))]
		fn set_input_delegate(&self, delegate: Option<&AnyObject>) {
			self.ivars().input_delegate.replace(delegate.map(Weak::from));
		}

		#[unsafe(method_id(tokenizer))]
		fn tokenizer(&self) -> Retained<AnyObject> {
			self.string_tokenizer()
		}

		#[unsafe(method_id(positionWithinRange:farthestInDirection:))]
		fn position_within_range(
			&self,
			range: &UITextRange,
			direction: isize,
		) -> Option<Retained<UITextPosition>> {
			range_end(range, matches!(direction, uikit::LAYOUT_DIRECTION_LEFT | uikit::LAYOUT_DIRECTION_UP))
		}

		#[unsafe(method_id(characterRangeByExtendingPosition:inDirection:))]
		fn character_range_by_extending(
			&self,
			position: &UITextPosition,
			direction: isize,
		) -> Option<Retained<UITextRange>> {
			self.extended_range(position, direction)
		}

		#[unsafe(method(baseWritingDirectionForPosition:inDirection:))]
		fn base_writing_direction(&self, _position: &UITextPosition, _direction: isize) -> isize {
			uikit::WRITING_DIRECTION_LTR
		}

		#[unsafe(method(setBaseWritingDirection:forRange:))]
		fn set_base_writing_direction(&self, _direction: isize, _range: &UITextRange) {}

		#[unsafe(method(firstRectForRange:))]
		fn first_rect_for_range(&self, range: &UITextRange) -> CGRect {
			let document = self.ivars().document.borrow();
			cg(text::span_of(Some(range))
				.map_or_else(|| document.caret(), |span| document.first_rect(span.start, span.end)))
		}

		#[unsafe(method(caretRectForPosition:))]
		fn caret_rect_for_position(&self, position: &UITextPosition) -> CGRect {
			let document = self.ivars().document.borrow();
			cg(text::offset_of(Some(position))
				.map_or_else(|| document.caret(), |at| document.caret_rect(at)))
		}

		#[unsafe(method_id(selectionRectsForRange:))]
		fn selection_rects_for_range(
			&self,
			range: &UITextRange,
		) -> Retained<NSArray<UITextSelectionRect>> {
			self.selection_rects(range)
		}

		#[unsafe(method_id(closestPositionToPoint:))]
		fn closest_position_to_point(&self, point: CGPoint) -> Option<Retained<UITextPosition>> {
			let document = self.ivars().document.borrow();
			let at = document.closest(to_point(point));
			Some(Retained::into_super(TextPosition::new(at, document.revision())))
		}

		#[unsafe(method_id(closestPositionToPoint:withinRange:))]
		fn closest_position_within_range(
			&self,
			point: CGPoint,
			range: &UITextRange,
		) -> Option<Retained<UITextPosition>> {
			self.closest_within(point, range)
		}

		#[unsafe(method_id(characterRangeAtPoint:))]
		fn character_range_at_point(&self, point: CGPoint) -> Option<Retained<UITextRange>> {
			let document = self.ivars().document.borrow();
			let (start, end) = document.character_at(to_point(point));
			Some(Retained::into_super(TextRange::new(start, end, document.revision())))
		}

		// The keyboard's floating cursor (the space bar held as a
		// trackpad). `UIKit` moves the caret itself: after it tells the
		// view where the cursor is, each step selects the position nearest
		// it (`closestPositionToPoint:`, `setSelectedTextRange:`), inside
		// its own `selectionWillChange:` and `selectionDidChange:`. The view
		// only holds that point inside the field ([`Document::closest`]).
		#[unsafe(method(beginFloatingCursorAtPoint:))]
		fn begin_floating_cursor(&self, _point: CGPoint) {
			self.ivars().document.borrow_mut().set_floating(true);
		}

		#[unsafe(method(endFloatingCursor))]
		fn end_floating_cursor(&self) {
			self.ivars().document.borrow_mut().set_floating(false);
		}
	}

	// SAFETY: every `UITextInteractionDelegate` method is optional; the
	// signature matches the protocol's.
	unsafe impl UITextInteractionDelegate for StencilView {
		#[unsafe(method(interactionShouldBegin:atPoint:))]
		fn text_interaction_should_begin(&self, _interaction: &AnyObject, point: CGPoint) -> bool {
			self.field_takes(to_point(point))
		}
	}

	// SAFETY: every `UIScribbleInteractionDelegate` method is optional; the
	// signature matches the protocol's.
	unsafe impl UIScribbleInteractionDelegate for StencilView {
		#[unsafe(method(scribbleInteraction:shouldBeginAtLocation:))]
		fn scribble_should_begin(&self, _interaction: &AnyObject, location: CGPoint) -> bool {
			self.field_takes(to_point(location))
		}
	}

	// SAFETY: the signatures match `UIIndirectScribbleInteractionDelegate`'s
	// required methods; the element identifiers are the `NSNumber`s
	// `requestElementsInRect` hands out, and the completion blocks take the
	// types the protocol declares (an array of them, a `UITextInput`
	// responder or nil).
	unsafe impl UIIndirectScribbleInteractionDelegate for StencilView {
		#[unsafe(method(indirectScribbleInteraction:requestElementsInRect:completion:))]
		fn scribble_request_elements(
			&self,
			_interaction: &AnyObject,
			rect: CGRect,
			completion: &DynBlock<dyn Fn(*mut NSArray<NSNumber>)>,
		) {
			let elements: Vec<Retained<NSNumber>> = self
				.find_text_fields(rect)
				.into_iter()
				.map(|field| NSNumber::new_u64(field.id))
				.collect();
			let elements = NSArray::from_retained_slice(&elements);
			completion.call((Retained::as_ptr(&elements).cast_mut(),));
		}

		#[unsafe(method(indirectScribbleInteraction:isElementFocused:))]
		fn scribble_is_element_focused(&self, _interaction: &AnyObject, element: &AnyObject) -> bool {
			let focused = self.ivars().document.borrow().field().map(|field| field.id);
			focused.is_some() && focused == element_id(element)
		}

		#[unsafe(method(indirectScribbleInteraction:frameForElement:))]
		fn scribble_frame_for_element(&self, _interaction: &AnyObject, element: &AnyObject) -> CGRect {
			let id = element_id(element);
			let fields = self.ivars().text_fields.borrow();
			cg(fields
				.iter()
				.find(|field| Some(field.id) == id)
				.map_or_default(|field| field.frame.as_drect()))
		}

		#[unsafe(method(indirectScribbleInteraction:focusElementIfNeeded:referencePoint:completion:))]
		fn scribble_focus_element(
			&self,
			_interaction: &AnyObject,
			element: &AnyObject,
			point: CGPoint,
			completion: &DynBlock<dyn Fn(*mut AnyObject)>,
		) {
			if let Some(id) = element_id(element) {
				self.dispatch(Event::FocusTextField { id, at: to_point(point).as_vec2() });
			}
			let focused = self.ivars().document.borrow().field().is_some();
			let this: &AnyObject = self;
			let responder = if focused {
				std::ptr::from_ref(this).cast_mut()
			} else {
				std::ptr::null_mut()
			};
			completion.call((responder,));
		}
	}
);

/// Seconds between a held hardware key's repeats.
const KEY_REPEAT_INTERVAL: f64 = 1.0 / 30.0;

/// Repeat-timer ticks before a held hardware key starts repeating (half a
/// second).
const KEY_REPEAT_DELAY: u32 = 15;

/// `rect` as a `CGRect`.
const fn cg(rect: DRect) -> CGRect {
	uikit::rect(rect.x, rect.y, rect.w, rect.h)
}

/// `point` in view points.
const fn to_point(point: CGPoint) -> DVec2 {
	DVec2 { x: point.x, y: point.y }
}

/// The text field id of a Scribble element identifier (the `NSNumber`s
/// `indirectScribbleInteraction:requestElementsInRect:completion:` hands out).
fn element_id(element: &AnyObject) -> Option<u64> {
	element.downcast_ref::<NSNumber>().map(NSNumber::as_u64)
}

/// The range between two of the document's positions.
fn range_between(from: &UITextPosition, to: &UITextPosition) -> Option<Retained<UITextRange>> {
	let (from, to) = (text::stamp_of(Some(from))?, text::stamp_of(Some(to))?);
	// Held across a text change if either end was ([`Document::moved`]).
	let revision = from.revision.min(to.revision);
	Some(Retained::into_super(TextRange::new(from.offset, to.offset, revision)))
}

/// The start (`start`) or end of one of the document's ranges.
fn range_end(range: &UITextRange, start: bool) -> Option<Retained<UITextPosition>> {
	let span = text::span_of(Some(range))?;
	let at = if start { span.start } else { span.end };
	Some(Retained::into_super(TextPosition::new(at, span.revision)))
}

/// The input system's view of the document (`UITextInput` bodies that can
/// fail, outside `define_class!` where `?` works) and its edits.
impl StencilView {
	/// The document's text in `range`.
	fn text_in(&self, range: &UITextRange) -> Option<Retained<NSString>> {
		let span = text::span_of(Some(range))?;
		Some(text::ns(&self.ivars().document.borrow().text_in(span.start, span.end)))
	}

	/// The highlight of `range`: one rect per line it covers.
	fn selection_rects(&self, range: &UITextRange) -> Retained<NSArray<UITextSelectionRect>> {
		let Some(span) = text::span_of(Some(range)) else {
			return NSArray::new();
		};
		let rects: Vec<Retained<UITextSelectionRect>> = self
			.ivars()
			.document
			.borrow()
			.highlights(span.start, span.end)
			.into_iter()
			.map(|highlight| Retained::into_super(SelectionRect::new(highlight)))
			.collect();
		NSArray::from_retained_slice(&rects)
	}

	/// The position nearest `point` inside `range`.
	fn closest_within(
		&self,
		point: CGPoint,
		range: &UITextRange,
	) -> Option<Retained<UITextPosition>> {
		let span = text::span_of(Some(range))?;
		let document = self.ivars().document.borrow();
		let at = document.closest(to_point(point));
		Some(Retained::into_super(TextPosition::new(
			at.clamp(span.start, span.end),
			document.revision(),
		)))
	}

	/// `position` moved by `offset`, while inside the document
	/// ([`Document::moved`]).
	fn moved_position(
		&self,
		position: &UITextPosition,
		offset: isize,
	) -> Option<Retained<UITextPosition>> {
		let at = text::stamp_of(Some(position))?;
		let document = self.ivars().document.borrow();
		let moved = document.moved(at.offset, offset, at.revision)?;
		Some(Retained::into_super(TextPosition::new(moved, document.revision())))
	}

	/// The range from `position` one character in `direction` (to the end
	/// of the document for other directions).
	fn extended_range(
		&self,
		position: &UITextPosition,
		direction: isize,
	) -> Option<Retained<UITextRange>> {
		let at = text::stamp_of(Some(position))?;
		let document = self.ivars().document.borrow();
		let end = document.end();
		let other = match direction {
			uikit::LAYOUT_DIRECTION_LEFT | uikit::LAYOUT_DIRECTION_UP => at.offset.saturating_sub(1),
			uikit::LAYOUT_DIRECTION_RIGHT => (at.offset + 1).min(end),
			_ => end,
		};
		Some(Retained::into_super(TextRange::new(at.offset, other, at.revision)))
	}

	/// Runs `edit`, an edit the input system makes (it types, composes,
	/// deletes or moves the selection): the app's reports while it runs
	/// are its outcome, which the input system is not told about.
	fn edit(&self, edit: impl FnOnce()) {
		let was = self.ivars().editing.replace(true);
		edit();
		self.ivars().editing.set(was);
	}

	/// The `UITextInputStringTokenizer` over the document, made the first
	/// time one is asked for.
	fn string_tokenizer(&self) -> Retained<AnyObject> {
		self
			.ivars()
			.tokenizer
			.get_or_init(|| {
				let class = AnyClass::get(c"UITextInputStringTokenizer")
					.expect("UIKit defines UITextInputStringTokenizer");
				// SAFETY: `initWithTextInput:` is the tokenizer's designated
				// initializer, taking this `UITextInput` responder.
				unsafe {
					let tokenizer: Allocated<AnyObject> = msg_send![class, alloc];
					msg_send![tokenizer, initWithTextInput: self]
				}
			})
			.clone()
	}

	/// Whether the text interaction's edit menu offers `action` over the
	/// focused field: Copy and Cut over a selection, Paste while the
	/// pasteboard holds text or an image, Select All unless everything is
	/// selected, Select at a caret in text; `UIKit`'s own items (Look Up,
	/// Translate, Share…, which read the document) as `UIResponder` answers
	/// them.
	fn field_performs(&self, action: Sel, sender: Option<&AnyObject>) -> bool {
		let (selection, end) = {
			let document = self.ivars().document.borrow();
			(document.selection(), document.end())
		};
		let selected = selection.0 != selection.1;
		match edit_action(action) {
			Some(EditCommand::Copy | EditCommand::Cut) => selected,
			Some(EditCommand::Paste) => clipboard::has_content(),
			Some(EditCommand::SelectAll) => selection != (0, end),
			Some(_) => false,
			None if action == sel!(select:) => !selected && end > 0,
			// SAFETY: forwarding the same selector and arguments to UIView.
			None => unsafe { msg_send![super(self), canPerformAction: action, withSender: sender] },
		}
	}

	/// The edit menu's Select: the word around the caret, as the tokenizer
	/// finds it (the one after the caret, else the one before), selected as
	/// the input system selects (`setSelectedTextRange:`), which it is told
	/// of.
	fn select_word(&self) {
		let (start, end) = self.ivars().document.borrow().selection();
		if start != end {
			return;
		}
		let tokenizer = self.string_tokenizer();
		let at = TextPosition::new(start, self.ivars().document.borrow().revision());
		let word = |direction: isize| -> Option<Retained<UITextRange>> {
			// SAFETY: `rangeEnclosingPosition:withGranularity:inDirection:`
			// takes one of the document's positions, a `UITextGranularity` and
			// a `UITextDirection` (both `NSInteger`) and returns a range of the
			// document's or nil.
			unsafe {
				msg_send![
					&*tokenizer,
					rangeEnclosingPosition: &*at,
					withGranularity: uikit::TEXT_GRANULARITY_WORD,
					inDirection: direction
				]
			}
		};
		let range =
			word(uikit::STORAGE_DIRECTION_FORWARD).or_else(|| word(uikit::STORAGE_DIRECTION_BACKWARD));
		let Some(span) = text::span_of(range.as_deref()).filter(|span| span.start != span.end) else {
			return;
		};
		let changes = Changes { selection: true, ..Changes::default() };
		self.notify(changes, false);
		self.select_text(span.start, span.end);
		self.notify(changes, true);
	}

	/// Holds a `UITextInteraction` over the focused field while one is
	/// focused (none before iOS 13): made for each field focus moves to,
	/// removed when the field goes.
	fn sync_text_interaction(&self) {
		let iv = self.ivars();
		let field = iv.document.borrow().field().map(|field| field.id);
		let held = iv.text_interaction.borrow().as_ref().map(|&(_, id)| id);
		if field == held {
			return;
		}
		if let Some((old, _)) = iv.text_interaction.take() {
			// SAFETY: `removeInteraction:` takes one of the view's
			// interactions.
			let _: () = unsafe { msg_send![self, removeInteraction: &*old] };
		}
		if let Some(id) = field
			&& let Some(interaction) = self.add_text_interaction()
		{
			iv.text_interaction.replace(Some((interaction, id)));
		}
	}

	/// Adds a `UITextInteraction` for editable text over the document, its
	/// gestures beginning only inside the focused field
	/// (`interactionShouldBegin:atPoint:`). Its recognizers hold back no
	/// touch's end (`delaysTouchesEnded`): a tap anywhere reaches the app at
	/// once, not after its double tap gave up, and one inside the field
	/// still focuses and brings the keyboard. Its caret shows at once
	/// ([`Self::activate_selection_display`]). `None` before iOS 13.
	fn add_text_interaction(&self) -> Option<Retained<AnyObject>> {
		let class = AnyClass::get(c"UITextInteraction")?;
		let this: &AnyObject = self;
		// SAFETY: `textInteractionForMode:` takes a `UITextInteractionMode`
		// (`NSInteger`) and returns an interaction or nil; `setTextInput:`
		// takes this `UITextInput` responder and `setDelegate:` an object
		// answering the delegate's optional methods (both held weakly: the
		// view owns the interaction); `addInteraction:` takes a
		// `UIInteraction`, which it is; `setDelaysTouchesEnded:` takes a
		// `BOOL`, on the recognizers the interaction added.
		unsafe {
			let interaction: Option<Retained<AnyObject>> =
				msg_send![class, textInteractionForMode: uikit::TEXT_INTERACTION_EDITABLE];
			let interaction = interaction?;
			let _: () = msg_send![&*interaction, setTextInput: this];
			let _: () = msg_send![&*interaction, setDelegate: this];
			let before = self.recognizers();
			let _: () = msg_send![self, addInteraction: &*interaction];
			for recognizer in self.recognizers() {
				if !before.iter().any(|old| std::ptr::eq(&**old, &*recognizer)) {
					let _: () = msg_send![&*recognizer, setDelaysTouchesEnded: false];
				}
			}
			self.activate_selection_display();
			Some(interaction)
		}
	}

	/// Activates the `UITextSelectionDisplayInteraction` a text interaction
	/// adds with itself (iOS 17+), which draws its caret, selection and
	/// handles: `UIKit` leaves it inactive when the view is first responder
	/// already (as it always is) until a tap lands in the field, so the field
	/// focused another way showed no caret while typing (its own hides under
	/// text interaction, `.hosted`). Once active, it shows the caret whenever
	/// the view is first responder and follows the selection.
	fn activate_selection_display(&self) {
		self.each_selection_display(|display| {
			// SAFETY: on a `UITextSelectionDisplayInteraction`, `setActivated:`
			// takes a `BOOL` and `layoutManagedSubviews` takes nothing.
			unsafe {
				let _: () = msg_send![display, setActivated: true];
				let _: () = msg_send![display, layoutManagedSubviews];
			}
		});
	}

	/// Runs `f` on each `UITextSelectionDisplayInteraction` among the view's
	/// interactions: none before iOS 17 ([`displays_selection`]) or without
	/// a text interaction.
	fn each_selection_display(&self, f: impl Fn(&AnyObject)) {
		let Some(class) = AnyClass::get(c"UITextSelectionDisplayInteraction") else {
			return;
		};
		// SAFETY: `interactions` returns an array of the view's interactions
		// (or nil).
		let list: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![self, interactions] };
		for interaction in list.iter().flatten() {
			// SAFETY: `isKindOfClass:` takes a class and returns a BOOL.
			let display: bool = unsafe { msg_send![&*interaction, isKindOfClass: class] };
			if display {
				f(&interaction);
			}
		}
	}

	/// The view's gesture recognizers.
	fn recognizers(&self) -> Vec<Retained<AnyObject>> {
		// SAFETY: `gestureRecognizers` returns an array of the view's
		// recognizers, or nil.
		let list: Option<Retained<NSArray<AnyObject>>> =
			unsafe { msg_send![self, gestureRecognizers] };
		list.map_or_default(|list| list.iter().collect())
	}

	/// `UITextAutocorrectionType` and `UITextSpellCheckingType`: yes in an
	/// input taking prose ([`Document::autocorrects`]), else no.
	fn prose_trait(&self) -> isize {
		if self.ivars().document.borrow().autocorrects() {
			uikit::TRAIT_YES
		} else {
			uikit::TRAIT_NO
		}
	}

	/// The app's text may have changed or its caret moved without the input
	/// system (a key other than delete, a touch): the document drops what
	/// the input system typed ([`Document::forget_typed`]), telling it so
	/// unless it is the one editing.
	fn forget_typed(&self) {
		let iv = self.ivars();
		if !iv.document.borrow().has_typed() {
			return;
		}
		let tell = !iv.editing.get();
		let changes = Changes { text: true, selection: true, geometry: false };
		if tell {
			self.notify(changes, false);
		}
		iv.document.borrow_mut().forget_typed();
		if tell {
			self.notify(changes, true);
		}
	}

	/// Text the input system commits: typed text, or the composition's end
	/// and its result.
	fn commit_text(&self, text: String) {
		if !self.ivars().document.borrow().is_composing() {
			if self.type_text(&text) {
				self.ivars().document.borrow_mut().typed(&text);
			}
			return;
		}
		self.ivars().document.borrow_mut().take_marked();
		self.ivars().document.borrow_mut().typed(&text);
		self.dispatch(Event::Preedit { text: String::new(), cursor: None });
		if !text.is_empty() {
			self.dispatch(Event::Text(text));
		}
	}

	/// The IME's marked text became `text` (empty: the composition ended
	/// without text), `selected` selecting inside it.
	fn compose(&self, text: String, selected: NSRange) {
		let event = if text.is_empty() {
			self.ivars().document.borrow_mut().take_marked();
			Event::Preedit { text, cursor: None }
		} else {
			let cursor = self.ivars().document.borrow_mut().set_marked(
				text.clone(),
				selected.location,
				selected.length,
			);
			Event::Preedit { text, cursor: Some(cursor) }
		};
		self.edit(|| {
			self.dispatch(event);
		});
	}

	/// The input system moved the selection to UTF-16 `start..end`: the
	/// field's goes along (inside the marked text while composing).
	fn select_text(&self, start: usize, end: usize) {
		let moved = self.ivars().document.borrow_mut().select(start, end);
		if let Some((anchor, focus)) = moved {
			self.edit(|| {
				self.dispatch(Event::SelectText { anchor, focus });
			});
		}
	}

	/// The input system replaced `range` with `text` (Apple Pencil wrote,
	/// scratched words out or joined them; autocorrection; dictation): the
	/// field selects the range and types the text over it. Without a field,
	/// in what the input system typed, the characters before the caret back
	/// to where the two differ are deleted and the rest typed
	/// ([`Document::retype`]). While composing, or for another range without
	/// a field, the text commits at the selection.
	fn replace_text(&self, range: &UITextRange, text: String) {
		let span = text::span_of(Some(range));
		let replaced = span.and_then(|span| {
			self
				.ivars()
				.document
				.borrow_mut()
				.replace(span.start, span.end, &text)
		});
		let retyped = span.filter(|_| replaced.is_none()).and_then(|span| {
			self
				.ivars()
				.document
				.borrow_mut()
				.retype(span.start, span.end, &text)
		});
		self.edit(|| {
			if let Some((anchor, focus)) = replaced {
				self.dispatch(Event::SelectText { anchor, focus });
				self.dispatch(Event::Text(text));
			} else if let Some((gone, typed)) = retyped {
				for _ in 0..gone {
					self.tap_key(Key::Backspace, Held::default());
				}
				if !typed.is_empty() {
					self.dispatch(Event::Text(typed));
				}
			} else {
				self.commit_text(text);
			}
		});
	}

	/// Whether a touch or writing at `at` goes to the focused field: inside
	/// its box, where the app has nothing over it ([`Event::TouchTextField`];
	/// not while the app is busy).
	fn field_takes(&self, at: DVec2) -> bool {
		let inside = self.ivars().document.borrow().writes_at(at);
		inside && self.dispatch(Event::TouchTextField { at: at.as_vec2() })
	}

	/// The text fields in `rect` Apple Pencil may write into, as the app
	/// answers [`Event::FindTextFields`] (none while it is busy).
	fn find_text_fields(&self, rect: CGRect) -> Vec<TextFieldFrame> {
		self.ivars().text_fields.replace(Vec::new());
		let rect =
			DRect { x: rect.origin.x, y: rect.origin.y, w: rect.size.width, h: rect.size.height };
		self.dispatch(Event::FindTextFields { rect: rect.as_rect() });
		self.ivars().text_fields.borrow().clone()
	}

	/// `inputView`: an empty view that hides the keyboard, unless it is
	/// wanted or a page inside holds first responder (UIKit walks up the
	/// responder chain to here when its field has none).
	fn keyboard_input_view(&self) -> Option<Retained<UIView>> {
		if self.ivars().keyboard.get() || self.page_is_first_responder() {
			return None;
		}
		let empty = self.ivars().no_keyboard.get_or_init(|| {
			let frame = uikit::rect(0.0, 0.0, 0.0, 0.0);
			// SAFETY: `initWithFrame:` is UIView's designated initializer.
			unsafe { msg_send![UIView::alloc(self.mtm()), initWithFrame: frame] }
		});
		Some(empty.clone())
	}

	/// `inputAccessoryView`: the key row for our keyboard, never a subview's.
	fn keyboard_accessory_view(&self) -> Option<Retained<UIView>> {
		let iv = self.ivars();
		if !iv.keyboard.get() || self.page_is_first_responder() {
			return None;
		}
		iv.key_row
			.borrow()
			.as_ref()
			.map(|row| Retained::into_super(Retained::into_super(row.clone())))
	}
}

impl StencilView {
	/// Creates the view with its `CAMetalLayer`, opaque over `background`
	/// until the first frame.
	pub(crate) fn new(mtm: MainThreadMarker, background: stencil_color::Rgba) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(ViewIvars {
			client: RefCell::new(None),
			attached: Cell::new(false),
			queued: RefCell::new(Vec::new()),
			wake_queued: Arc::new(AtomicBool::new(false)),
			link: RefCell::new(None),
			frame_gate: crate::FrameGate::default(),
			frame_rate: Cell::new(None),
			screen_hz: Cell::new(60.0),
			backgrounded: Cell::new(false),
			frame_requested: Cell::new(false),
			drawable_target: Cell::new(None),
			timer: RefCell::new(None),
			timer_deadline: Cell::new(0.0),
			held_key: RefCell::new(None),
			held_ticks: Cell::new(0),
			reported: Cell::new(None),
			overscan: Cell::new(0.0),
			resizing: Cell::new(false),
			document: RefCell::new(Document::default()),
			editing: Cell::new(false),
			text_fields: RefCell::new(Vec::new()),
			ime: Cell::new(true),
			keyboard: Cell::new(false),
			marked_style: RefCell::new(None),
			input_delegate: RefCell::new(None),
			tokenizer: OnceCell::new(),
			no_keyboard: OnceCell::new(),
			shortcuts: OnceCell::new(),
			dark: Cell::new(false),
			reduce_motion: Cell::new(false),
			#[cfg(feature = "reduce-transparency")]
			reduce_transparency: Cell::new(false),
			increase_contrast: Cell::new(false),
			differentiate_without_color: Cell::new(false),
			fingers: RefCell::new(Fingers::default()),
			hover: OnceCell::new(),
			pencil_hover: Cell::new(false),
			control: Cell::new(false),
			right_alt: Cell::new(false),
			event_time: Cell::new(None),
			predicted: RefCell::new(Vec::new()),
			key_row: RefCell::new(None),
			menu: RefCell::new(Vec::new()),
			edit_menu: OnceCell::new(),
			edit_items: Cell::new(None),
			edit_rect: Cell::new(DRect::default()),
			text_interaction: RefCell::new(None),
			loupe: RefCell::new(None),
		});
		let frame = uikit::rect(0.0, 0.0, 0.0, 0.0);
		// SAFETY: `initWithFrame:` is UIView's designated initializer.
		let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
		let layer = view.metal_layer();
		layer.setOpaque(background.0[3] >= 1.0);
		// SAFETY: plain property setters; the color is a live `UIColor`.
		unsafe {
			let _: () = msg_send![&*view, setMultipleTouchEnabled: true];
			// Rotation, scene resizes and the keyboard animate the view's
			// bounds while it already shows the frame drawn at the new size:
			// that frame stays unscaled, its top centered and clipped to the
			// in-between bounds, instead of stretched to them.
			let _: () = msg_send![&*view, setContentMode: uikit::CONTENT_MODE_TOP];
			let _: () = msg_send![&*view, setClipsToBounds: true];
			let _: () = msg_send![&*view, setBackgroundColor: &*uikit::color(background)];
		}
		view.add_pencil_interaction();
		view.add_hover_recognizer();
		view.add_scroll_recognizer();
		view.add_scribble_interactions();
		view.show_shortcuts(false);
		view
	}

	/// Shows iPadOS's shortcuts bar (`on`: the system's undo, redo and paste
	/// groups, over the software keyboard) or hides it. The view is first
	/// responder all along for hardware keys, and with the keyboard down
	/// the bar would float over the window's foot all along, its height
	/// taken from the app as keyboard.
	fn show_shortcuts(&self, on: bool) {
		// SAFETY: `inputAssistantItem` returns the responder's
		// `UITextInputAssistantItem`, whose group properties are arrays of
		// `UIBarButtonItemGroup`s (copied by the setters).
		unsafe {
			let item: Retained<AnyObject> = msg_send![self, inputAssistantItem];
			let [leading, trailing] = self.ivars().shortcuts.get_or_init(|| {
				[msg_send![&*item, leadingBarButtonGroups], msg_send![&*item, trailingBarButtonGroups]]
			});
			let none: &AnyObject = &NSArray::<AnyObject>::new();
			let leading: &AnyObject = if on { leading } else { none };
			let trailing: &AnyObject = if on { trailing } else { none };
			let _: () = msg_send![&*item, setLeadingBarButtonGroups: leading];
			let _: () = msg_send![&*item, setTrailingBarButtonGroups: trailing];
		}
	}

	/// Has Apple Pencil write only into the app's text fields (Scribble): a
	/// `UIScribbleInteraction` keeps writing that starts outside the focused
	/// field from taking the view, and a `UIIndirectScribbleInteraction`
	/// finds the other fields under the pencil and focuses the one written
	/// in (see the module docs).
	fn add_scribble_interactions(&self) {
		let delegate: &AnyObject = self;
		for name in [c"UIScribbleInteraction", c"UIIndirectScribbleInteraction"] {
			let Some(class) = AnyClass::get(name) else {
				continue;
			};
			// SAFETY: `initWithDelegate:` is both interactions' initializer,
			// taking an object answering their delegate protocol (held weakly:
			// the view owns the interaction); `addInteraction:` takes a
			// `UIInteraction`, which both are.
			unsafe {
				let interaction: Allocated<AnyObject> = msg_send![class, alloc];
				let interaction: Retained<AnyObject> =
					msg_send![interaction, initWithDelegate: delegate];
				let _: () = msg_send![self, addInteraction: &*interaction];
			}
		}
	}

	/// Has a `UIPencilInteraction` report Apple Pencil double taps and
	/// squeezes to the view (none before iOS 12.1, which lacks the class).
	fn add_pencil_interaction(&self) {
		let Some(class) = AnyClass::get(c"UIPencilInteraction") else {
			return;
		};
		let delegate: &AnyObject = self;
		// SAFETY: `init` makes an enabled interaction; `setDelegate:` takes an
		// object answering the delegate's optional methods (held weakly: the
		// view owns the interaction); `addInteraction:` takes a
		// `UIInteraction`, which `UIPencilInteraction` is.
		unsafe {
			let interaction: Allocated<AnyObject> = msg_send![class, alloc];
			let interaction: Retained<AnyObject> = msg_send![interaction, init];
			let _: () = msg_send![&*interaction, setDelegate: delegate];
			let _: () = msg_send![self, addInteraction: &*interaction];
		}
	}

	/// Has a `UIHoverGestureRecognizer` report Apple Pencil's hover to the
	/// view ([`Self::pencil_hover`]); none before iPadOS 16.1, whose
	/// recognizer lacks `zOffset` and sees no pencil.
	fn add_hover_recognizer(&self) {
		let Some(class) = AnyClass::get(c"UIHoverGestureRecognizer") else {
			return;
		};
		if !class.responds_to(sel!(zOffset)) {
			return;
		}
		let target: &AnyObject = self;
		// SAFETY: `initWithTarget:action:` takes an object answering the
		// one-argument action (held weakly: the view owns the recognizer);
		// `setCancelsTouchesInView:` takes a `BOOL`; `addGestureRecognizer:`
		// takes a `UIGestureRecognizer`, which the recognizer is.
		let recognizer = unsafe {
			let recognizer: Allocated<AnyObject> = msg_send![class, alloc];
			let recognizer: Retained<AnyObject> =
				msg_send![recognizer, initWithTarget: target, action: sel!(stencilHover:)];
			let _: () = msg_send![&*recognizer, setCancelsTouchesInView: false];
			let _: () = msg_send![self, addGestureRecognizer: &*recognizer];
			recognizer
		};
		let _ = self.ivars().hover.set(recognizer);
	}

	/// Has a `UIPanGestureRecognizer` that takes no touches (fingers on the
	/// screen stay the view's own) report an iPad trackpad's two-finger
	/// scrolls and a mouse's wheel ([`Self::wheel_scroll`]): UIKit hands
	/// those to no view's touch methods, only to recognizers that allow
	/// scroll types (iPadOS 13.4+; none before).
	fn add_scroll_recognizer(&self) {
		let Some(class) = AnyClass::get(c"UIPanGestureRecognizer") else {
			return;
		};
		if !class.responds_to(sel!(setAllowedScrollTypesMask:)) {
			return;
		}
		let target: &AnyObject = self;
		let no_touches: &AnyObject = &NSArray::<AnyObject>::new();
		// SAFETY: `initWithTarget:action:` takes an object answering the
		// one-argument action (held weakly: the view owns the recognizer);
		// `setAllowedScrollTypesMask:` takes a `UIScrollTypeMask`
		// (`NSInteger`), `setAllowedTouchTypes:` an array of `NSNumber`s
		// (empty: no touch type), `setCancelsTouchesInView:` a `BOOL`;
		// `addGestureRecognizer:` takes a `UIGestureRecognizer`, which the
		// recognizer is, and retains it.
		unsafe {
			let recognizer: Allocated<AnyObject> = msg_send![class, alloc];
			let recognizer: Retained<AnyObject> =
				msg_send![recognizer, initWithTarget: target, action: sel!(stencilScroll:)];
			let _: () =
				msg_send![&*recognizer, setAllowedScrollTypesMask: uikit::SCROLL_TYPE_MASK_ALL];
			let _: () = msg_send![&*recognizer, setAllowedTouchTypes: no_touches];
			let _: () = msg_send![&*recognizer, setCancelsTouchesInView: false];
			let _: () = msg_send![self, addGestureRecognizer: &*recognizer];
		}
	}

	/// The scroll recognizer moved ([`Self::add_scroll_recognizer`]): its
	/// travel since the last call reaches the app as a precise, phased
	/// [`Event::Scroll`] at the pointer, positive toward the end as the DOM
	/// has it (UIKit's translation follows the fingers, with the system's
	/// scroll direction applied). UIKit sends no momentum: the document
	/// coasts on after the fingers lift.
	fn wheel_scroll(&self, recognizer: &AnyObject) {
		// SAFETY: `state` returns a `UIGestureRecognizerState` (`NSInteger`).
		let state: isize = unsafe { msg_send![recognizer, state] };
		let phase = match state {
			uikit::gesture_state::BEGAN => ScrollPhase::Began,
			uikit::gesture_state::CHANGED => ScrollPhase::Changed,
			uikit::gesture_state::ENDED => ScrollPhase::Ended,
			uikit::gesture_state::CANCELLED => ScrollPhase::Canceled,
			_ => return,
		};
		let flags_known = recognizer.class().responds_to(sel!(modifierFlags));
		// SAFETY: `locationInView:` and `translationInView:` return points in
		// this view; `setTranslation:inView:` takes a point and the view;
		// `modifierFlags` (answered: checked above) returns the
		// `UIKeyModifierFlags` (`NSInteger`) held.
		let (pos, moved, flags): (CGPoint, CGPoint, isize) = unsafe {
			let pos: CGPoint = msg_send![recognizer, locationInView: self];
			let moved: CGPoint = msg_send![recognizer, translationInView: self];
			let _: () = msg_send![recognizer, setTranslation: CGPoint::new(0.0, 0.0), inView: self];
			let flags: isize = if flags_known {
				msg_send![recognizer, modifierFlags]
			} else {
				0
			};
			(pos, moved, flags)
		};
		let scroll = Event::Scroll {
			pos: to_point(pos).as_vec2(),
			dx: -moved.x,
			dy: -moved.y,
			precise: true,
			phase,
			momentum: ScrollPhase::None,
			mods: keys::held(flags).modifiers(Keymap::Apple),
		};
		self.deliver(scroll, CACurrentMediaTime(), Vec::new());
	}

	/// The view's backing layer, a [`MetalLayer`] (`layerClass`).
	pub(crate) fn metal_layer(&self) -> Retained<CAMetalLayer> {
		// SAFETY: `layer` takes nothing and returns the backing `CALayer`,
		// which `layerClass` makes a `CAMetalLayer`.
		let layer: Retained<AnyObject> = unsafe { msg_send![self, layer] };
		layer
			.downcast::<CAMetalLayer>()
			.expect("layerClass is CAMetalLayer")
	}

	/// Installs the app, starts the frame clock and observers, and runs
	/// `attached` followed by the first resize + frame (once laid out).
	pub(crate) fn attach(&self, app: Box<dyn App>, host: Host) {
		let iv = self.ivars();
		iv.dark.set(self.is_dark());
		iv.reduce_motion
			.set(UIAccessibilityIsReduceMotionEnabled().as_bool());
		#[cfg(feature = "reduce-transparency")]
		iv.reduce_transparency
			.set(uikit::UIAccessibilityIsReduceTransparencyEnabled().as_bool());
		iv.increase_contrast
			.set(uikit::UIAccessibilityDarkerSystemColorsEnabled().as_bool());
		iv.differentiate_without_color
			.set(uikit::UIAccessibilityShouldDifferentiateWithoutColor().as_bool());
		self.start_display_link();
		let observer: &AnyObject = self;
		// SAFETY: the observer implements the selector taking an
		// NSNotification and lives as long as the window; the name is an
		// immutable UIKit constant.
		unsafe {
			let center = NSNotificationCenter::defaultCenter();
			for name in [
				UIAccessibilityReduceMotionStatusDidChangeNotification,
				#[cfg(feature = "reduce-transparency")]
				uikit::UIAccessibilityReduceTransparencyStatusDidChangeNotification,
				uikit::UIAccessibilityDarkerSystemColorsStatusDidChangeNotification,
				uikit::UIAccessibilityShouldDifferentiateWithoutColorDidChangeNotification,
			] {
				center.addObserver_selector_name_object(
					observer,
					sel!(stencilReduceMotionChanged:),
					Some(name),
					None,
				);
			}
		}
		iv.client.replace(Some(Client { app, host }));
		iv.attached.set(true);
		self.with_client(|app, host| app.attached(host));
		self.notify_resize();
	}

	/// Stops the display link, timer and sounds, and drops the app (right away,
	/// or when its running callback returns): the scene went away.
	pub(crate) fn detach(&self) {
		let iv = self.ivars();
		iv.attached.set(false);
		#[cfg(feature = "notifications")]
		super::notify::window_closed(self);
		#[cfg(feature = "sound")]
		crate::sound::stop_all();
		if let Some(link) = iv.link.replace(None) {
			link.invalidate();
		}
		if let Some(timer) = iv.timer.replace(None) {
			timer.invalidate();
		}
		let observer: &AnyObject = self;
		// SAFETY: removing this observer from every notification.
		unsafe { NSNotificationCenter::defaultCenter().removeObserver(observer) };
		drop(iv.client.take());
	}

	/// Whether the app is attached.
	pub(crate) fn is_attached(&self) -> bool {
		self.ivars().attached.get()
	}

	/// The last reported dark appearance.
	pub(crate) fn dark_appearance(&self) -> bool {
		self.ivars().dark.get()
	}

	/// The last reported Reduce Motion setting.
	pub(crate) fn reduce_motion(&self) -> bool {
		self.ivars().reduce_motion.get()
	}

	/// Last reported reduced-transparency preference.
	#[cfg(feature = "reduce-transparency")]
	pub(crate) fn reduce_transparency(&self) -> bool {
		self.ivars().reduce_transparency.get()
	}

	/// Last reported higher-contrast preference.
	pub(crate) fn increase_contrast(&self) -> bool {
		self.ivars().increase_contrast.get()
	}

	/// Last reported Differentiate Without Color preference.
	pub(crate) fn differentiate_without_color(&self) -> bool {
		self.ivars().differentiate_without_color.get()
	}

	/// The size of the app's window in points: the view's without its
	/// overscan.
	pub(crate) fn size(&self) -> DSize {
		let size = uikit::bounds(self).size;
		DSize { w: (size.width - self.overscan()).max(0.0), h: size.height }
	}

	/// How much of the view's right side is overscan, in points.
	pub(crate) fn overscan(&self) -> f64 {
		self.ivars().overscan.get()
	}

	/// Makes the view's rightmost `points` its overscan: the strip under the
	/// right safe-area inset, which [`Self::size`] leaves out. The app lays
	/// its window out beside it and draws into a surface that covers it
	/// ([`Host::overscan`]).
	pub(crate) fn set_overscan(&self, points: CGFloat) {
		if self.ivars().overscan.replace(points) != points {
			// SAFETY: `setNeedsLayout` takes nothing.
			let _: () = unsafe { msg_send![self, setNeedsLayout] };
		}
	}

	/// Device pixels per point.
	pub(crate) fn scale(&self) -> f64 {
		// SAFETY: `contentScaleFactor` takes nothing and returns a `CGFloat`.
		unsafe { msg_send![self, contentScaleFactor] }
	}

	/// Cached refresh of the current screen.
	pub(crate) fn display_hz(&self) -> f64 {
		self.ivars().screen_hz.get()
	}

	/// Sets the user's frame ceiling and updates the preferred link range.
	pub(crate) fn set_frame_limit(&self, hz: Option<f64>) {
		let iv = self.ivars();
		if iv.frame_gate.set_limit(hz)
			&& let Some(link) = iv.link.borrow().as_ref()
		{
			self.apply_frame_limit(link);
		}
	}

	/// Caps the display link at `hz` frames a second while the app's frames
	/// need no more (paced ambient animation or idle), letting ProMotion
	/// drop from 120 Hz to 30 or 60 Hz; `None` restores the full range.
	pub(crate) fn set_frame_rate(&self, hz: Option<f64>) {
		let iv = self.ivars();
		if iv.frame_rate.replace(hz) != hz
			&& let Some(link) = iv.link.borrow().as_ref()
		{
			self.apply_frame_limit(link);
		}
	}

	/// Pauses the display link and cancels pending frame timers when the
	/// scene enters the background so no GPU-refused frame or idle wakeup
	/// fires during background grace; returning to foreground clears it.
	pub(crate) fn set_backgrounded(&self, on: bool) {
		let iv = self.ivars();
		if iv.backgrounded.replace(on) == on {
			return;
		}
		if on {
			if let Some(link) = iv.link.borrow().as_ref() {
				link.setPaused(true);
			}
			if let Some(timer) = iv.timer.replace(None) {
				timer.invalidate();
			}
			iv.timer_deadline.set(0.0);
			iv.drawable_target.set(None);
		} else if iv.frame_requested.get()
			&& let Some(link) = iv.link.borrow().as_ref()
		{
			link.setPaused(false);
		}
	}

	/// Applies the preferred range without changing the frame gate: the
	/// system may choose a different refresh than the link requests.
	fn apply_frame_limit(&self, link: &CADisplayLink) {
		let iv = self.ivars();
		let screen = uikit::screen(self);
		// SAFETY: UIScreen.maximumFramesPerSecond returns NSInteger.
		let maximum: isize = unsafe { msg_send![&*screen, maximumFramesPerSecond] };
		let hz = if maximum > 0 { maximum as f64 } else { 60.0 };
		iv.screen_hz.set(hz);
		let user = iv.frame_gate.limit().filter(|cap| *cap < hz);
		let ambient = iv.frame_rate.get().filter(|cap| *cap < hz);
		let effective = match (user, ambient) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		};
		let range = if let Some(cap) = effective {
			let cap = (hz / f64::from(crate::refreshes_per_frame(hz, Some(cap)))) as f32;
			CAFrameRateRange::new(cap, cap, cap)
		} else {
			let max = hz as f32;
			CAFrameRateRange::new(60.0_f32.min(max), max, max)
		};
		link.setPreferredFrameRateRange(range);
	}

	/// Requests a display-link frame.
	pub(crate) fn request_frame(&self) {
		let iv = self.ivars();
		iv.frame_requested.set(true);
		if !iv.backgrounded.get()
			&& let Some(link) = iv.link.borrow().as_ref()
		{
			link.setPaused(false);
		}
	}

	/// Requests a frame after `seconds`; an earlier pending deadline wins.
	pub(crate) fn request_frame_after(&self, seconds: f64) {
		if seconds <= 0.0 {
			self.request_frame();
			return;
		}
		let iv = self.ivars();
		if iv.backgrounded.get() {
			iv.frame_requested.set(true);
			return;
		}
		let due = CACurrentMediaTime() + seconds;
		if iv.timer.borrow().is_some() && iv.timer_deadline.get() <= due {
			return;
		}
		if let Some(old) = iv.timer.replace(None) {
			old.invalidate();
		}
		let target: &AnyObject = self;
		// SAFETY: the target implements `stencilTimerFired:` taking the
		// NSTimer, and the timer retains it until it fires or is invalidated.
		let timer = unsafe {
			NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
				seconds,
				target,
				sel!(stencilTimerFired:),
				None,
				false,
			)
		};
		// SAFETY: scheduling on the main run loop from the main thread; the
		// mode is an immutable Foundation constant.
		unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
		iv.timer_deadline.set(due);
		iv.timer.replace(Some(timer));
	}

	/// Enables (`Some`) or disables text input. The input system hears of
	/// the app's own changes to the field's text and selection (not of the
	/// outcome of its edits); turning text input off ends a composition.
	/// The field's geometry moving, as it does a frame after every edit,
	/// the keyboard's own included, only lays the text interaction's caret
	/// and handles out again ([`Self::sync_text_interaction`]: one over each
	/// field focused). The input delegate hears of no selection change
	/// then, which it would take for a caret moved under the keyboard, as
	/// `WebKit` and Chromium tell it of none for typing; before iOS 17
	/// ([`displays_selection`]) it is the only one to lay them out.
	/// The software keyboard stays up while text input stays on and goes
	/// with it; a tap brings it up ([`Self::tapped`]). Focus moving between
	/// an input that takes prose and one that does not turns autocorrection
	/// on or off in the keyboard showing.
	pub(crate) fn set_text_input(&self, input: Option<&TextInput>) {
		let iv = self.ivars();
		let mut changes = iv.document.borrow().changes(input);
		let was = {
			let document = iv.document.borrow();
			(document.autocorrects(), document.secret())
		};
		let relaid = changes.geometry && displays_selection();
		changes.selection |= changes.geometry && !relaid;
		let tell = !iv.editing.get();
		if tell {
			self.notify(changes, false);
		}
		iv.document.borrow_mut().set_input(input.cloned());
		if tell {
			self.notify(changes, true);
		}
		self.sync_text_interaction();
		if relaid {
			self.each_selection_display(|display| {
				// SAFETY: on a `UITextSelectionDisplayInteraction`,
				// `setNeedsSelectionUpdate` takes nothing.
				let _: () = unsafe { msg_send![display, setNeedsSelectionUpdate] };
			});
		}
		let keyboard = input.is_some() && iv.keyboard.get();
		self.show_keyboard(keyboard);
		let now = {
			let document = iv.document.borrow();
			(document.autocorrects(), document.secret())
		};
		if keyboard && now != was {
			self.reload_input_views();
		}
	}

	/// Takes the app document's touch slop (points), which tells the text
	/// document's taps from pans ([`super::host::Host::set_touch_slop`]).
	pub(crate) fn set_touch_slop(&self, slop: f64) {
		self.ivars().document.borrow_mut().set_touch_slop(slop);
	}

	/// A tap of `kind` (stencil-ui's `HostRequest::Tapped`, reported after
	/// the text input it focused): brings the software keyboard up over a
	/// focused field when such a tap does ([`keyboard_touch`]), and makes
	/// the view first responder again if it lost that (iPadOS's
	/// hide-keyboard key resigns it; a page or a presented controller can
	/// keep it): the field takes typing and its keyboard shows. With the
	/// keyboard already meant up, UIKit fetches the input views again, so a
	/// keyboard it lost (an app or pane switch) comes back.
	pub(crate) fn tapped(&self, kind: PointerType) {
		if !self.ivars().document.borrow().is_on() {
			return;
		}
		let raise = keyboard_touch(kind);
		let was_up = self.ivars().keyboard.get();
		if raise {
			self.show_keyboard(true);
		}
		// SAFETY: `isFirstResponder` and `becomeFirstResponder` take nothing
		// and return a BOOL.
		unsafe {
			let first: bool = msg_send![self, isFirstResponder];
			if !first {
				tracing::debug!("first responder again");
				let _: bool = msg_send![self, becomeFirstResponder];
			}
		}
		if raise && was_up {
			self.reload_input_views();
		}
	}

	/// The app is active again (its scene came back): with text input on,
	/// the view takes first responder back, unless a web view's page holds
	/// it, and UIKit fetches its input views again, so typing reaches the
	/// focused field and its keyboard returns. A keyboard the user put away
	/// stays away: its input view is the empty one
	/// ([`Self::withholds_keyboard`]).
	pub(crate) fn activated(&self) {
		if !self.ivars().document.borrow().is_on() {
			return;
		}
		// SAFETY: `isFirstResponder` and `becomeFirstResponder` take nothing
		// and return a BOOL.
		unsafe {
			let first: bool = msg_send![self, isFirstResponder];
			if !first {
				if super::webview::holds_first_responder(self) {
					return;
				}
				tracing::debug!("first responder again on activation");
				let _: bool = msg_send![self, becomeFirstResponder];
			}
		}
		self.reload_input_views();
	}

	/// Shows the system edit menu `menu` (a `UIEditMenuInteraction`,
	/// replacing one that shows) beside its rect: the items it offers that
	/// the view can perform ([`offers`]; Paste only while the pasteboard
	/// holds text), each reaching the app as its [`Event::Command`] through
	/// `copy:`, `cut:`, `paste:` and `selectAll:` on the view, made first
	/// responder for them. Shows nothing when it would offer nothing.
	pub(crate) fn show_edit_menu(&self, menu: &EditMenu) {
		let commands =
			[EditCommand::Copy, EditCommand::Cut, EditCommand::Paste, EditCommand::SelectAll];
		if !commands.into_iter().any(|command| offers(menu, command)) {
			return;
		}
		let (Some(class), Some(configurations)) =
			(AnyClass::get(c"UIEditMenuInteraction"), AnyClass::get(c"UIEditMenuConfiguration"))
		else {
			return;
		};
		let iv = self.ivars();
		let interaction = iv.edit_menu.get_or_init(|| {
			let delegate: &AnyObject = self;
			// SAFETY: `initWithDelegate:` is the interaction's initializer,
			// taking an object answering the delegate's optional methods
			// (held weakly: the view owns the interaction); `addInteraction:`
			// takes a `UIInteraction`, which it is.
			unsafe {
				let interaction: Allocated<AnyObject> = msg_send![class, alloc];
				let interaction: Retained<AnyObject> =
					msg_send![interaction, initWithDelegate: delegate];
				let _: () = msg_send![self, addInteraction: &*interaction];
				interaction
			}
		});
		iv.edit_items.set(Some(*menu));
		let r = menu.rect.as_drect();
		iv.edit_rect.set(r);
		let at = CGPoint::new(r.x + r.w / 2.0, r.y);
		let no_identifier: Option<&AnyObject> = None;
		// SAFETY: `isFirstResponder` and `becomeFirstResponder` take nothing
		// and return a BOOL; `configurationWithIdentifier:sourcePoint:` takes
		// an optional identifier and a point in the interaction's view and
		// returns a configuration, which `presentEditMenuWithConfiguration:`
		// takes.
		unsafe {
			let first: bool = msg_send![self, isFirstResponder];
			if !first {
				let _: bool = msg_send![self, becomeFirstResponder];
			}
			let configuration: Retained<AnyObject> = msg_send![
				configurations,
				configurationWithIdentifier: no_identifier,
				sourcePoint: at
			];
			let _: () = msg_send![&**interaction, presentEditMenuWithConfiguration: &*configuration];
		}
	}

	/// Shows the loupe magnifying the view around `at` (view points) as the
	/// app drags a selection handle of its own, moving it while it shows;
	/// `None` hides it. A `UITextLoupeSession`: nothing before iOS 17.
	pub(crate) fn show_loupe(&self, at: Option<DVec2>) {
		let iv = self.ivars();
		let Some(at) = at else {
			if let Some(loupe) = iv.loupe.take() {
				// SAFETY: `invalidate` takes nothing.
				let _: () = unsafe { msg_send![&*loupe, invalidate] };
			}
			return;
		};
		let point = CGPoint::new(at.x, at.y);
		if let Some(loupe) = iv.loupe.borrow().as_ref() {
			// SAFETY: `moveToPoint:withCaretRect:trackingCaret:` takes a point
			// and a rect in the session's view and a `BOOL`: the loupe follows
			// the point, not a caret.
			let _: () = unsafe {
				msg_send![
					&**loupe,
					moveToPoint: point,
					withCaretRect: uikit::rect(at.x, at.y, 0.0, 0.0),
					trackingCaret: false
				]
			};
			return;
		}
		let Some(class) = AnyClass::get(c"UITextLoupeSession") else {
			return;
		};
		let no_widget: Option<&UIView> = None;
		// SAFETY: `beginLoupeSessionAtPoint:fromSelectionWidgetView:inView:`
		// takes a point in the view, an optional selection handle view (none:
		// the app draws its handles) and the view, and returns the session or
		// nil.
		let loupe: Option<Retained<AnyObject>> = unsafe {
			msg_send![
				class,
				beginLoupeSessionAtPoint: point,
				fromSelectionWidgetView: no_widget,
				inView: self
			]
		};
		iv.loupe.replace(loupe);
	}

	/// Tells the input delegate the document's text or selection will
	/// change (`did`: changed).
	fn notify(&self, changes: Changes, did: bool) {
		let delegate = self
			.ivars()
			.input_delegate
			.borrow()
			.as_ref()
			.and_then(Weak::load);
		let Some(delegate) = delegate else {
			return;
		};
		let this: &AnyObject = self;
		// SAFETY: `UITextInputDelegate`'s four methods take the text-input
		// responder.
		unsafe {
			// A program edit can replace the text and move the insertion point
			// together. UIKit tracks its selection separately from the value.
			if changes.selection && !did {
				let _: () = msg_send![&*delegate, selectionWillChange: this];
			}
			if changes.text {
				if did {
					let _: () = msg_send![&*delegate, textDidChange: this];
				} else {
					let _: () = msg_send![&*delegate, textWillChange: this];
				}
			}
			if changes.selection && did {
				let _: () = msg_send![&*delegate, selectionDidChange: this];
			}
		}
	}

	/// The app's answer to [`Event::FindTextFields`].
	pub(crate) fn set_text_fields(&self, fields: &[TextFieldFrame]) {
		self.ivars().text_fields.replace(fields.to_vec());
	}

	/// Turns input methods on (the default) or off in focused text fields:
	/// off, the software keyboard offers only keyboards that type ASCII.
	pub(crate) fn set_ime(&self, on: bool) {
		if self.ivars().ime.replace(on) != on && self.ivars().keyboard.get() {
			self.reload_input_views();
		}
	}

	/// Ends the composition in progress without committing it: the app
	/// committed it itself. The document keeps it as typed text, and the
	/// input delegate hears that the text changed, so the keyboard drops
	/// its own composition.
	pub(crate) fn discard_composition(&self) {
		let iv = self.ivars();
		if !iv.document.borrow().is_composing() {
			return;
		}
		let tell = !iv.editing.get();
		let changes = Changes { text: true, selection: true, geometry: false };
		if tell {
			self.notify(changes, false);
		}
		{
			let mut document = iv.document.borrow_mut();
			let text = document.take_marked();
			document.typed(&text);
		}
		if tell {
			self.notify(changes, true);
		}
	}

	/// Replaces the row of keys above the software keyboard (`None`:
	/// none).
	pub(crate) fn set_key_row(&self, keys: Option<Vec<RowKey>>) {
		let row = keys.map(|keys| KeyRowView::new(self.mtm(), keys, self));
		self.ivars().key_row.replace(row);
		self.ivars().control.set(false);
		if self.ivars().keyboard.get() {
			self.reload_input_views();
		}
	}

	/// The window menu's accelerators apply to hardware keys (`None`
	/// removes them).
	pub(crate) fn set_menu(&self, menu: Option<&crate::Menu>) {
		let entries = menu.map_or_default(|menu| {
			menu::resolve(menu, menu::Target::Web(Keymap::Apple), &crate::app_identity().name)
		});
		self.ivars().menu.replace(entries);
	}

	/// The flag every [`Proxy`](crate::Proxy) of this view shares: set while
	/// a wake waits on the main queue.
	pub(crate) fn wake_queued(&self) -> Arc<AtomicBool> {
		Arc::clone(&self.ivars().wake_queued)
	}

	/// Delivers a [`Proxy::wake`](crate::Proxy::wake) to the app (queued when
	/// a callback is running).
	pub(crate) fn wake(&self) {
		if !self.ivars().attached.get() {
			return;
		}
		if self.with_client(|app, host| app.wake(host)).is_none() {
			self.ivars().queued.borrow_mut().push(Queued::Wake);
		}
	}

	/// When the touch, coalesced touch sample or Apple Pencil gesture being
	/// delivered happened (its `timestamp`), `None` outside them.
	pub(crate) fn event_time(&self) -> Option<f64> {
		self.ivars().event_time.get()
	}

	/// The predicted samples of the pen move being delivered, empty
	/// otherwise.
	pub(crate) fn predicted(&self) -> Vec<PointerSample> {
		self.ivars().predicted.borrow().clone()
	}

	/// Raw touches for the touch sequence in progress (see
	/// [`Fingers::set_raw`]).
	pub(crate) fn set_raw_touches(&self, raw: bool) {
		self.ivars().fingers.borrow_mut().set_raw(raw);
	}

	/// Delivers an event to the app; returns whether it was consumed.
	pub(crate) fn dispatch(&self, event: Event) -> bool {
		let iv = self.ivars();
		if !iv.attached.get() {
			return false;
		}
		let taken = iv.client.borrow_mut().take();
		let Some(mut client) = taken else {
			iv.queued.borrow_mut().push(Queued::Event(event));
			return false;
		};
		let consumed = client.app.event(&mut client.host, event);
		self.restore_client(client);
		consumed
	}

	/// A key of the row above the keyboard was tapped.
	pub(crate) fn row_key(&self, key: &RowKey) {
		match key {
			RowKey::Control => {
				let held = !self.ivars().control.get();
				self.set_control(held);
			},
			RowKey::Key { key, .. } => {
				self.forget_typed();
				let control = self.take_control();
				self.tap_key(*key, Held { ctrl: control, ..Held::default() });
			},
			RowKey::Text(text) => {
				// Typed past the input system: it no longer knows what is
				// before the caret.
				self.forget_typed();
				self.type_text(text);
			},
		}
	}

	/// Types `text` from the software keyboard or the key row: a newline
	/// is Return, one character with the row's Control held is that
	/// Control chord (both drop the input system's typed text: the app's
	/// moves on), anything else is committed text. Returns whether it was
	/// committed as text.
	fn type_text(&self, text: &str) -> bool {
		if text == "\n" {
			self.forget_typed();
			self.tap_key(Key::Enter, Held::default());
			return false;
		}
		let mut chars = text.chars();
		if let (Some(ch), None) = (chars.next(), chars.next())
			&& self.take_control()
		{
			self.forget_typed();
			self.tap_key(Key::Char(ch), Held { ctrl: true, ..Held::default() });
			return false;
		}
		self.dispatch(Event::Text(text.to_owned()));
		true
	}

	/// Presses and releases `key` with `held` (the key row, the software
	/// keyboard's Return and delete). Named keys report their keys' codes;
	/// a software character key has no physical key, and what it would type
	/// unshifted is unknown.
	fn tap_key(&self, key: Key, held: Held) {
		let chars = conventions::named_characters(key)
			.or(match key {
				Key::Char(ch) => Some(ch),
				_ => None,
			})
			.map_or_default(String::from);
		let mods = held.modifiers(Keymap::Apple);
		let (code, unshifted) = match key {
			Key::Char(_) => (Code::Unidentified, None),
			key => key.us_physical(),
		};
		let stroke = Stroke { key, code, unshifted };
		self.press(stroke, chars.clone(), held, mods);
		self.dispatch(stroke.event(chars, mods, false));
	}

	/// A key-down: [`Event::Key`] first, then (unconsumed) the window
	/// menu's accelerators, the Edit-menu equivalents and, with text input
	/// on, the text system's key bindings. Returns whether anything took it.
	fn press(&self, stroke: Stroke, chars: String, held: Held, mods: Modifiers) -> bool {
		if self.dispatch(stroke.event(chars, mods, true)) {
			return true;
		}
		// Chords by their US keys on non-Latin layouts (⌘С copies).
		let key = crate::input::latin_key(stroke.key, stroke.code);
		let command =
			menu::find_accelerator(&self.ivars().menu.borrow(), key, mods, Keymap::Apple).cloned();
		if let Some(command) = command {
			if let Some(event) = popup::perform(command) {
				self.dispatch(event);
			}
			return true;
		}
		let text_input = if self.ivars().document.borrow().is_on() {
			conventions::TextInput::On
		} else {
			conventions::TextInput::Off
		};
		match conventions::binding(key, held, Keymap::Apple, text_input) {
			Some(Binding::Menu(command)) => self.dispatch(Event::Command(command)),
			Some(Binding::Text(command)) => {
				if let Some(command) = command {
					self.dispatch(Event::Command(command));
				}
				true
			},
			None => false,
		}
	}

	/// Hardware presses: the ones the app did not take, which go on to
	/// UIKit (text input, key commands).
	fn presses(&self, presses: &NSSet<UIPress>, down: bool) -> Vec<Retained<UIPress>> {
		let mut unhandled = Vec::new();
		for press in presses.iter() {
			// SAFETY: `key` takes nothing and returns the press's `UIKey`, if
			// it is a keyboard press.
			let key: Option<Retained<UIKey>> = unsafe { msg_send![&*press, key] };
			let taken = key.is_some_and(|key| self.hardware_key(&key, down));
			if !taken {
				unhandled.push(press);
			}
		}
		unhandled
	}

	/// One hardware key going down or up; whether the app took it. Keys
	/// belong to the IME while it composes.
	fn hardware_key(&self, key: &UIKey, down: bool) -> bool {
		// SAFETY: `UIKey`'s properties: an `NSInteger` HID usage, the
		// `UIKeyModifierFlags` and two non-null strings.
		let (usage, flags, typed, unmodified): (
			isize,
			isize,
			Retained<NSString>,
			Retained<NSString>,
		) = unsafe {
			(
				msg_send![key, keyCode],
				msg_send![key, modifierFlags],
				msg_send![key, characters],
				msg_send![key, charactersIgnoringModifiers],
			)
		};
		if keys::is_right_alt(usage) {
			self.ivars().right_alt.set(down);
		}
		if !down
			&& self
				.ivars()
				.held_key
				.borrow()
				.as_ref()
				.is_some_and(|(held, ..)| *held == usage)
		{
			self.stop_repeat();
		}
		if self.ivars().document.borrow().is_composing() {
			return false;
		}
		let held = keys::held(flags);
		let unmodified = unmodified.to_string();
		let code = keys::physical(usage);
		let key = keys::key(usage, code, &unmodified, held.shift);
		// UIKit sends one press however long a key is held, and repeats only
		// what its text system handles: Backspace alone goes there while
		// text input is on, deleting through `deleteBackward` as the software
		// keyboard's delete does and repeating while held.
		if key == Key::Backspace && held == Held::default() && self.ivars().document.borrow().is_on()
		{
			return false;
		}
		let stroke = Stroke { key, code, unshifted: keys::unshifted(&unmodified, flags) };
		let chars = keys::characters(usage, key, &typed.to_string());
		let mut mods = held.modifiers(Keymap::Apple);
		mods.alt_right = held.alt && self.ivars().right_alt.get();
		if down {
			self.stop_repeat();
			// One the app took never reaches the input system, which then no
			// longer knows what is before the caret.
			let taken = self.press(stroke, chars.clone(), held, mods);
			if taken {
				self.forget_typed();
				// ⌘ chords are commands (new tab, close), which never repeat.
				if !code.is_modifier() && !held.meta {
					self.start_repeat(usage, stroke.event(chars, mods, true));
				}
			}
			taken
		} else {
			self.dispatch(stroke.event(chars, mods, false))
		}
	}

	/// Repeats key-down `event` of the key at HID usage `usage` while it is
	/// held, every [`KEY_REPEAT_INTERVAL`] after [`KEY_REPEAT_DELAY`] ticks:
	/// UIKit sends one press however long a key is held and repeats only
	/// what its text system types.
	fn start_repeat(&self, usage: isize, mut event: Event) {
		if let Event::Key { repeat, .. } = &mut event {
			*repeat = true;
		}
		let target: &AnyObject = self;
		// SAFETY: the target implements `stencilKeyRepeat:` taking the
		// NSTimer, and the timer retains it until it is invalidated.
		let timer = unsafe {
			NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
				KEY_REPEAT_INTERVAL,
				target,
				sel!(stencilKeyRepeat:),
				None,
				true,
			)
		};
		// SAFETY: scheduling on the main run loop from the main thread; the
		// mode is an immutable Foundation constant.
		unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
		self.ivars().held_ticks.set(0);
		self.ivars().held_key.replace(Some((usage, event, timer)));
	}

	/// Stops repeating the held key, if one repeats.
	fn stop_repeat(&self) {
		if let Some((_, _, timer)) = self.ivars().held_key.take() {
			timer.invalidate();
		}
	}

	/// Holds or releases the key row's Control.
	fn set_control(&self, held: bool) {
		self.ivars().control.set(held);
		if let Some(row) = self.ivars().key_row.borrow().as_ref() {
			row.set_control(held);
		}
	}

	/// Whether the key row's Control was held; it is released.
	fn take_control(&self) -> bool {
		let held = self.ivars().control.get();
		if held {
			self.set_control(false);
		}
		held
	}

	/// Shows or hides the software keyboard (and the key row and the
	/// shortcuts bar with it). The view controller lays the view out again:
	/// hidden, the keyboard's room goes at once
	/// ([`Self::withholds_keyboard`]).
	fn show_keyboard(&self, on: bool) {
		if self.ivars().keyboard.replace(on) != on {
			tracing::debug!(on, "software keyboard");
			self.show_shortcuts(on);
			self.reload_input_views();
			// SAFETY: `superview` takes nothing and returns the parent view
			// (the controller's root) or nil; `setNeedsLayout` takes nothing.
			unsafe {
				let root: Option<Retained<UIView>> = msg_send![self, superview];
				if let Some(root) = root {
					let _: () = msg_send![&*root, setNeedsLayout];
				}
			}
		}
	}

	/// Whether this view itself is first responder, not a view inside it.
	fn is_first_responder(&self) -> bool {
		// SAFETY: `isFirstResponder` takes nothing and returns a BOOL.
		unsafe { msg_send![self, isFirstResponder] }
	}

	/// Whether a view inside this one (a web view's page) is first responder.
	/// UIKit looks for input views up the responder chain, so ours would
	/// replace the page's.
	fn page_is_first_responder(&self) -> bool {
		!self.is_first_responder() && super::webview::holds_first_responder(self)
	}

	/// Whether the view hides the keyboard with its empty `inputView`.
	/// Only then can layout ignore the keyboard frame UIKit last reported.
	pub(crate) fn withholds_keyboard(&self) -> bool {
		self.is_first_responder() && !self.ivars().keyboard.get()
	}

	/// Has UIKit fetch `inputView` and `inputAccessoryView` again.
	fn reload_input_views(&self) {
		// SAFETY: `reloadInputViews` takes nothing.
		let _: () = unsafe { msg_send![self, reloadInputViews] };
	}

	/// Touches began, ended or were canceled: one by one through the finger
	/// tracker to the app, each touch's events delivered at its time before
	/// the next touch is taken (the app asks for raw touches while a
	/// finger's `PointerDown` is delivered). Touches lifting are told to
	/// the document first ([`Self::lifted`]).
	fn touches(&self, touches: &NSSet<UITouch>, phase: Phase) {
		let iv = self.ivars();
		for touch in touches.iter() {
			let touch = self.touch(&touch);
			match phase {
				Phase::Began => iv.document.borrow_mut().pressed(touch.pos),
				Phase::Ended | Phase::Canceled => {
					let lift = iv.document.borrow_mut().lifted(phase == Phase::Canceled);
					self.lifted(lift, touch.kind);
				},
			}
			let events = {
				let mut fingers = iv.fingers.borrow_mut();
				match phase {
					Phase::Began => fingers.down(touch),
					Phase::Ended => fingers.up(&touch),
					Phase::Canceled => fingers.cancel(touch.key),
				}
			};
			for event in events {
				self.deliver(event, touch.time, Vec::new());
			}
			if touch.kind == PointerType::Pen && phase != Phase::Began {
				self.pencil_lifted();
			}
		}
	}

	/// The last contact on the view lifted as `lift`, the last one a
	/// `kind` touch. A tap or long press may move the caret: the input
	/// system's typed text goes ([`Self::forget_typed`]); pans, scrolls and
	/// pinches keep it. A press inside the focused field that the text
	/// interaction took (its tap, its loupe), which the app saw canceled,
	/// is the tap that brings the keyboard ([`Self::tapped`]).
	fn lifted(&self, lift: Lift, kind: PointerType) {
		match lift {
			Lift::Tap => self.forget_typed(),
			Lift::Taken => {
				let start = self.ivars().document.borrow().press_start();
				let interacts = self.ivars().text_interaction.borrow().is_some();
				if interacts && self.field_takes(start) {
					self.tapped(kind);
				}
			},
			Lift::Down | Lift::Moved => {},
		}
	}

	/// A phase of a hover over the view (the `UIHoverGestureRecognizer`'s
	/// action). Apple Pencil's (`zOffset` above 0 once in the hover; a
	/// trackpad's or mouse's stays at 0 and is ignored) moves the pen
	/// pointer unpressed, at pressure 0 and with its tilt (upright before
	/// iPadOS 16.4, which lacks the hover's angles), and leaves when the
	/// hover ends. While the pencil touches, its touch owns the pointer: no
	/// hover moves, and a hover ending then leaves after the lift
	/// ([`Self::pencil_lifted`]).
	fn pencil_hover(&self, recognizer: &AnyObject) {
		let iv = self.ivars();
		// SAFETY: `state` returns a `UIGestureRecognizerState` (`NSInteger`).
		let state: isize = unsafe { msg_send![recognizer, state] };
		let touching = iv.fingers.borrow().pen().is_some();
		match state {
			uikit::gesture_state::BEGAN | uikit::gesture_state::CHANGED if !touching => {},
			uikit::gesture_state::ENDED | uikit::gesture_state::CANCELLED if !touching => {
				self.pencil_hover_leave();
				return;
			},
			_ => return,
		}
		// SAFETY: `zOffset` (answered: checked when the recognizer was
		// added) returns a `CGFloat` in `0..=1`.
		let z: CGFloat = unsafe { msg_send![recognizer, zOffset] };
		if z <= 0.0 && !iv.pencil_hover.get() {
			return;
		}
		// SAFETY: `locationInView:` returns the hover's point in this view.
		let pos: CGPoint = unsafe { msg_send![recognizer, locationInView: self] };
		let class = recognizer.class();
		let tilt = if class.responds_to(sel!(altitudeAngle))
			&& class.responds_to(sel!(azimuthAngleInView:))
		{
			// SAFETY: both answered (checked above); they return radians as
			// `CGFloat`s, the azimuth measured in this view.
			let (altitude, azimuth): (CGFloat, CGFloat) = unsafe {
				(msg_send![recognizer, altitudeAngle], msg_send![recognizer, azimuthAngleInView: self])
			};
			gesture::tilt(altitude, azimuth)
		} else {
			Vec2::ZERO
		};
		let id = iv.fingers.borrow_mut().hover_id();
		iv.pencil_hover.set(true);
		let moved = Event::PointerMove {
			pos:     to_point(pos).as_vec2(),
			pressed: false,
			pointer: Pointer {
				kind: PointerType::Pen,
				id,
				pressure: 0.0,
				tilt,
				primary: true,
				eraser: false,
				activating: false,
			},
			mods:    Modifiers::default(),
		};
		self.deliver(moved, CACurrentMediaTime(), Vec::new());
	}

	/// Apple Pencil lifted or its touch was canceled: the hover it left
	/// leaves too unless the hover recognizer still (or again) follows it.
	fn pencil_lifted(&self) {
		let iv = self.ivars();
		if !iv.pencil_hover.get() || iv.fingers.borrow().pen().is_some() {
			return;
		}
		let hovering = iv.hover.get().is_some_and(|recognizer| {
			// SAFETY: `state` returns a `UIGestureRecognizerState`
			// (`NSInteger`).
			let state: isize = unsafe { msg_send![&**recognizer, state] };
			matches!(state, uikit::gesture_state::BEGAN | uikit::gesture_state::CHANGED)
		});
		if !hovering {
			self.pencil_hover_leave();
		}
	}

	/// Apple Pencil's hover ended: [`Event::PointerLeave`] if it moved the
	/// pointer since the last.
	fn pencil_hover_leave(&self) {
		if self.ivars().pencil_hover.replace(false) {
			self.deliver(Event::PointerLeave, CACurrentMediaTime(), Vec::new());
		}
	}

	/// Touches moved in UIKit event `event`: every touch's coalesced samples
	/// (oldest first) through the finger tracker to the app, each pointer
	/// move delivered at its sample's time and the pen's last one with the
	/// pen's predicted samples.
	fn moves(&self, touches: &NSSet<UITouch>, event: Option<&AnyObject>) {
		let touches: Vec<Retained<UITouch>> = touches.iter().collect();
		let mut samples = Vec::new();
		for touch in &touches {
			let coalesced = self.samples(touch, event, false);
			if coalesced.is_empty() {
				samples.push(self.touch(touch));
			} else {
				samples.extend(coalesced);
			}
		}
		{
			let mut document = self.ivars().document.borrow_mut();
			for sample in &samples {
				document.dragged(sample.pos);
			}
		}
		let (events, pen) = {
			let mut fingers = self.ivars().fingers.borrow_mut();
			(fingers.moved(&samples), fingers.pen())
		};
		let last_pen = events.iter().rposition(|(moved, _)| {
			matches!(moved, Event::PointerMove { pointer, .. } if pointer.kind == PointerType::Pen)
		});
		let mut predicted: Vec<PointerSample> = match (last_pen, pen) {
			(Some(_), Some(key)) => touches
				.iter()
				.find(|touch| touch_key(touch) == key)
				.map_or_default(|touch| self.samples(touch, event, true))
				.into_iter()
				.map(|sample| PointerSample {
					pos:      sample.pos.as_vec2(),
					pressure: sample.pressure,
					tilt:     sample.tilt,
					time:     sample.time,
				})
				.collect(),
			_ => Vec::new(),
		};
		for (index, (moved, time)) in events.into_iter().enumerate() {
			let predicted = if last_pen == Some(index) {
				std::mem::take(&mut predicted)
			} else {
				Vec::new()
			};
			self.deliver(moved, time, predicted);
		}
	}

	/// `touch`'s coalesced samples in UIKit event `event` (with `predicted`,
	/// its predicted ones instead), oldest first and keyed as `touch`; empty
	/// when UIKit has none.
	fn samples(&self, touch: &UITouch, event: Option<&AnyObject>, predicted: bool) -> Vec<Touch> {
		let Some(event) = event else {
			return Vec::new();
		};
		// SAFETY: `coalescedTouchesForTouch:` and `predictedTouchesForTouch:`
		// take one of the event's touches and return an array of touches, or
		// nil.
		let list: Option<Retained<NSArray<UITouch>>> = unsafe {
			if predicted {
				msg_send![event, predictedTouchesForTouch: touch]
			} else {
				msg_send![event, coalescedTouchesForTouch: touch]
			}
		};
		let key = touch_key(touch);
		list.map_or_default(|list| {
			list
				.iter()
				.map(|sample| Touch { key, ..self.touch(&sample) })
				.collect()
		})
	}

	/// Dispatches touch or Apple Pencil event `event`, which happened at
	/// `time`, with the predicted samples of a pen move: they are
	/// [`Self::event_time`] and [`Self::predicted`] while it is delivered.
	fn deliver(&self, event: Event, time: f64, predicted: Vec<PointerSample>) {
		let iv = self.ivars();
		iv.event_time.set(Some(time));
		iv.predicted.replace(predicted);
		self.dispatch(event);
		iv.predicted.replace(Vec::new());
		iv.event_time.set(None);
	}

	/// Apple Pencil was double-tapped (`pencilInteractionDidTap:`, iOS
	/// 12.1–17.4): neither its time nor its hover position is known.
	fn pencil_double_tap(&self) {
		self.dispatch(Event::Pencil {
			gesture:   PencilGesture::DoubleTap,
			phase:     ScrollPhase::None,
			preferred: preferred_pencil_action(PencilGesture::DoubleTap),
			pos:       None,
		});
	}

	/// Apple Pencil was double-tapped (`pencilInteraction:didReceiveTap:`,
	/// iOS 17.5+; the system then no longer calls `pencilInteractionDidTap:`).
	fn pencil_tap(&self, tap: &AnyObject) {
		let (time, pos) = pencil_pose(tap);
		let event = Event::Pencil {
			gesture: PencilGesture::DoubleTap,
			phase: ScrollPhase::None,
			preferred: preferred_pencil_action(PencilGesture::DoubleTap),
			pos,
		};
		self.deliver(event, time, Vec::new());
	}

	/// A phase of an Apple Pencil Pro squeeze
	/// (`pencilInteraction:didReceiveSqueeze:`, iOS 17.5+).
	fn pencil_squeeze(&self, squeeze: &AnyObject) {
		// SAFETY: `phase` returns a `UIPencilInteractionPhase` (`NSUInteger`).
		let phase: usize = unsafe { msg_send![squeeze, phase] };
		let Some(phase) = gesture::squeeze_phase(phase) else {
			tracing::debug!(phase, "unknown pencil squeeze phase");
			return;
		};
		let (time, pos) = pencil_pose(squeeze);
		let event = Event::Pencil {
			gesture: PencilGesture::Squeeze,
			phase,
			preferred: preferred_pencil_action(PencilGesture::Squeeze),
			pos,
		};
		self.deliver(event, time, Vec::new());
	}

	/// A `UITouch` (or a coalesced or predicted sample of one) as the finger
	/// tracker takes it.
	fn touch(&self, touch: &UITouch) -> Touch {
		// SAFETY: `UITouch`'s documented accessors with their C types; the
		// timestamp is on the `CACurrentMediaTime` clock.
		let (pos, kind, force, max_force, clicks, time): (
			CGPoint,
			isize,
			CGFloat,
			CGFloat,
			usize,
			f64,
		) = unsafe {
			(
				msg_send![touch, locationInView: self],
				msg_send![touch, type],
				msg_send![touch, force],
				msg_send![touch, maximumPossibleForce],
				msg_send![touch, tapCount],
				msg_send![touch, timestamp],
			)
		};
		let pencil = kind == uikit::touch_type::PENCIL;
		let tilt = if pencil {
			// SAFETY: as above; the azimuth is measured in this view.
			let (altitude, azimuth): (CGFloat, CGFloat) = unsafe {
				(msg_send![touch, altitudeAngle], msg_send![touch, azimuthAngleInView: self])
			};
			gesture::tilt(altitude, azimuth)
		} else {
			Vec2::ZERO
		};
		Touch {
			key: touch_key(touch),
			pos: DVec2 { x: pos.x, y: pos.y },
			kind: if pencil {
				PointerType::Pen
			} else {
				PointerType::Touch
			},
			pressure: if max_force > 0.0 {
				(force / max_force) as f32
			} else {
				0.0
			},
			tilt,
			clicks: u32::try_from(clicks).unwrap_or(u32::MAX),
			time,
		}
	}

	/// Keeps `contentScaleFactor` (the layer's `contentsScale`) at the
	/// display's scale; a `CAMetalLayer` view starts at 1.
	fn update_scale(&self) {
		// SAFETY: `traitCollection` returns the view's traits, whose
		// `displayScale` is a `CGFloat` (0 before the view is on screen).
		let scale: CGFloat = unsafe {
			let traits: Retained<AnyObject> = msg_send![self, traitCollection];
			msg_send![&*traits, displayScale]
		};
		let scale = if scale > 0.0 {
			scale
		} else {
			// SAFETY: `scale` takes nothing and returns a `CGFloat`.
			unsafe { msg_send![&*uikit::main_screen(), scale] }
		};
		if scale != self.scale() {
			// SAFETY: `setContentScaleFactor:` takes a `CGFloat`.
			let _: () = unsafe { msg_send![self, setContentScaleFactor: scale] };
			self.notify_resize();
		}
	}

	/// Whether the view's traits are dark.
	fn is_dark(&self) -> bool {
		// SAFETY: `traitCollection` returns the view's traits, whose
		// `userInterfaceStyle` is a `UIUserInterfaceStyle`.
		let style: isize = unsafe {
			let traits: Retained<AnyObject> = msg_send![self, traitCollection];
			msg_send![&*traits, userInterfaceStyle]
		};
		style == uikit::INTERFACE_STYLE_DARK
	}

	/// Emits [`Event::Appearance`] when dark mode flipped.
	fn appearance_changed(&self) {
		let dark = self.is_dark();
		if self.ivars().dark.replace(dark) != dark {
			tracing::debug!(dark, "appearance changed");
			self.dispatch(Event::Appearance { dark });
			if self.ivars().keyboard.get() {
				self.reload_input_views();
			}
		}
	}

	/// Creates the paused display link on the main run loop.
	fn start_display_link(&self) {
		let target: &AnyObject = self;
		// SAFETY: the target implements `stencilDisplayTick:` taking the
		// CADisplayLink; the link retains it until invalidated.
		let link: Retained<CADisplayLink> = unsafe {
			msg_send![
				CADisplayLink::class(),
				displayLinkWithTarget: target,
				selector: sel!(stencilDisplayTick:)
			]
		};
		link.setPaused(true);
		self.apply_frame_limit(&link);
		// SAFETY: scheduling on the main run loop from the main thread; the
		// mode is an immutable Foundation constant.
		unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
		self.ivars().link.replace(Some(link));
	}

	/// Display-link tick: one `frame`, then pause unless another was
	/// requested.
	fn tick(&self, link: &CADisplayLink) {
		let _span = tracing::trace_span!("display_link").entered();
		let iv = self.ivars();
		// No frame runs before the first size: an app the system started in
		// the background has no window yet, and its request waits for the
		// first `resized`, which runs it ([`Self::notify_resize`]).
		if !iv.frame_requested.get()
			|| iv.backgrounded.get()
			|| !iv.attached.get()
			|| iv.reported.get().is_none()
		{
			link.setPaused(true);
			return;
		}
		iv.drawable_target.set(None);
		self.draw_requested(link.targetTimestamp(), false);
		link.setPaused(!iv.frame_requested.get());
	}

	/// Runs the requested frame for `target` in the current refresh.
	fn draw_requested(&self, target: f64, returning_drawable: bool) {
		let iv = self.ivars();
		if !iv.frame_requested.get()
			|| (!returning_drawable && !iv.frame_gate.allows(target, iv.screen_hz.get()))
		{
			return;
		}
		iv.frame_requested.set(false);
		let time = FrameTime { now: CACurrentMediaTime(), target };
		if self
			.with_client(|app, host| {
				if !returning_drawable {
					iv.frame_gate.ran(target);
				}
				app.frame(host, time);
			})
			.is_none()
		{
			iv.frame_requested.set(true);
		}
	}

	/// Wakes this view if its drawable returns in time for `target`. The
	/// next tick stays requested in case it does not.
	pub(crate) fn request_frame_when_presentable(&self, target: f64) {
		self.request_frame();
		if CACurrentMediaTime() >= target {
			return;
		}
		self.ivars().drawable_target.set(Some(target));
		let view = MainThreadBound::new(Weak::from(self), self.mtm());
		crate::drawables::when_presentable(&self.metal_layer(), move || {
			DispatchQueue::main().exec_async(move || {
				if let Some(mtm) = MainThreadMarker::new()
					&& let Some(view) = view.into_inner(mtm).load()
				{
					view.draw_skipped(target);
				}
			});
		});
	}

	/// Only the update from the originating refresh can use this return.
	fn draw_skipped(&self, target: f64) {
		let iv = self.ivars();
		if iv.drawable_target.get() != Some(target) {
			return;
		}
		iv.drawable_target.set(None);
		if iv.attached.get() && !iv.backgrounded.get() && CACurrentMediaTime() < target {
			self.draw_requested(target, true);
		}
	}

	/// Whether the frame of a size change is running ([`Self::notify_resize`]).
	pub(crate) fn resizing(&self) -> bool {
		self.ivars().resizing.get()
	}

	/// UIKit can synchronously lay out inside `setFrame:`. Keep that
	/// mutation out of an app callback, coalescing adjacent placements
	/// but never crossing an intervening input or resize.
	pub(crate) fn place_frame(&self, frame: CGRect) {
		let iv = self.ivars();
		if iv.attached.get() && iv.client.borrow().is_none() {
			let mut queue = iv.queued.borrow_mut();
			if let Some(Queued::Place(previous)) = queue.last_mut() {
				*previous = frame;
			} else {
				queue.push(Queued::Place(frame));
			}
		} else {
			uikit::set_frame(self, frame);
		}
	}

	/// Presents the frames drawn while `on` inside the Core Animation
	/// transaction (`presentsWithTransaction`): the drawable of a size change
	/// shows in the same commit as the view's new bounds, instead of the old
	/// one stretched to them until a later refresh. The window turns the
	/// layer's flag on as it takes the size ([`Self::resizing`] says so), once
	/// the frame another thread is presenting is out: one presented after the
	/// flag turned on would open a transaction on that thread, whose commit
	/// lays UIKit's views out off the main thread. The presenter owns the
	/// reverse transition as well, before its next asynchronous frame.
	fn set_resizing(&self, on: bool) {
		self.ivars().resizing.set(on);
	}

	/// Size, scale or overscan changed: `resized` then a synchronous `frame`
	/// (deferred while backgrounded so UIKit layout passes keep the display
	/// link paused).
	fn notify_resize(&self) {
		let iv = self.ivars();
		if !iv.attached.get() {
			return;
		}
		let (size, scale, overscan) = (self.size(), self.scale(), self.overscan());
		let previous = iv.reported.get();
		if previous == Some((size, scale, overscan)) || size.w <= 0.0 || size.h <= 0.0 {
			return;
		}
		let backgrounded = iv.backgrounded.get();
		let requested = iv.frame_requested.replace(backgrounded);
		let now = CACurrentMediaTime();
		// Reported before the app runs: a size its callback sets
		// ([`Self::place_frame`]) is reported after it against this one, and
		// stays the last reported.
		iv.reported.set(Some((size, scale, overscan)));
		if !backgrounded {
			self.set_resizing(true);
		}
		let ran = self.with_client(|app, host| {
			app.resized(host, size.as_size(), scale);
			if !iv.backgrounded.get() {
				iv.frame_gate.ran(now);
				app.frame(host, FrameTime { now, target: now });
			} else {
				iv.frame_requested.set(true);
			}
		});
		self.set_resizing(false);
		if ran.is_none() {
			iv.reported.set(previous);
			iv.frame_requested.set(requested);
			iv.queued.borrow_mut().push(Queued::Resize);
			return;
		}
		match previous {
			None => tracing::info!(width = size.w, height = size.h, scale = scale, "window created"),
			Some((_, old, _)) if old.to_bits() != scale.to_bits() => {
				tracing::debug!(old, scale, "scale changed");
			},
			Some(_) => {},
		}
		if let Some(link) = iv.link.borrow().as_ref() {
			link.setPaused(iv.backgrounded.get() || !iv.frame_requested.get());
		}
	}

	/// Runs `f` with the app and host, then performs queued work. Returns
	/// `None` when the app is already running a callback (re-entrancy).
	fn with_client<R>(&self, f: impl FnOnce(&mut dyn App, &mut Host) -> R) -> Option<R> {
		let mut client = self.ivars().client.borrow_mut().take()?;
		let result = f(client.app.as_mut(), &mut client.host);
		self.restore_client(client);
		Some(result)
	}

	/// Puts the client back and drains queued work; drops it instead when
	/// the view was detached during the callback.
	fn restore_client(&self, client: Client) {
		if !self.ivars().attached.get() {
			drop(client);
			self.ivars().queued.borrow_mut().clear();
			return;
		}
		self.ivars().client.replace(Some(client));
		loop {
			let queued = std::mem::take(&mut *self.ivars().queued.borrow_mut());
			if queued.is_empty() {
				break;
			}
			for work in queued {
				match work {
					Queued::Event(event) => {
						self.dispatch(event);
					},
					Queued::Resize => self.notify_resize(),
					Queued::Place(frame) => {
						if self.ivars().attached.get() {
							uikit::set_frame(self, frame);
							// UIKit need not issue another layout callback when
							// this request came from within its layoutSubviews.
							self.notify_resize();
						}
					},
					Queued::Wake => self.wake(),
				}
			}
		}
	}
}

/// Whether a tap of `kind` brings the software keyboard up over a focused
/// field: a finger's does, Apple Pencil's only while the system expects no
/// handwriting (with Scribble on, a pencil tap on a field waits for
/// writing, as in `UIKit`'s own fields).
fn keyboard_touch(kind: PointerType) -> bool {
	kind != PointerType::Pen || !pencil_input_expected()
}

/// Whether a text interaction draws its caret, selection and handles
/// through a `UITextSelectionDisplayInteraction` (iOS 17+), which lays them
/// out again when asked ([`StencilView::set_text_input`]).
fn displays_selection() -> bool {
	AnyClass::get(c"UITextSelectionDisplayInteraction").is_some()
}

/// `UIScribbleInteraction.isPencilInputExpected`: Scribble is on and the
/// user is likely to write with Apple Pencil rather than type.
fn pencil_input_expected() -> bool {
	AnyClass::get(c"UIScribbleInteraction").is_some_and(|class| {
		// SAFETY: a class property returning a `BOOL`.
		unsafe { msg_send![class, isPencilInputExpected] }
	})
}

/// The finger tracker's key of `touch`: its address, stable while the
/// contact lasts.
fn touch_key(touch: &UITouch) -> usize {
	std::ptr::from_ref(touch).addr()
}

/// When a `UIPencilInteractionTap` or `UIPencilInteractionSqueeze` happened
/// (`timestamp`, on the `CACurrentMediaTime` clock) and where its
/// `hoverPose` had Apple Pencil over the view (`None` out of hover range).
fn pencil_pose(action: &AnyObject) -> (f64, Option<crate::Vec2>) {
	// SAFETY: `timestamp` returns an `NSTimeInterval`.
	let time: f64 = unsafe { msg_send![action, timestamp] };
	if !action.class().responds_to(sel!(hoverPose)) {
		return (time, None);
	}
	// SAFETY: `hoverPose` (answered, checked above) returns a
	// `UIPencilHoverPose` or nil.
	let pose: Option<Retained<AnyObject>> = unsafe { msg_send![action, hoverPose] };
	let pos = pose.map(|pose| {
		// SAFETY: `location` returns a `CGPoint` in the interaction's view.
		let at: CGPoint = unsafe { msg_send![&*pose, location] };
		DVec2 { x: at.x, y: at.y }.as_vec2()
	});
	(time, pos)
}

/// The action the user prefers for Apple Pencil gesture `kind` in Settings
/// (`UIPencilInteraction`'s class properties `preferredTapAction` and, iOS
/// 17.5+, `preferredSqueezeAction`); `Ignore` where the system has none.
fn preferred_pencil_action(kind: PencilGesture) -> PencilAction {
	let Some(class) = AnyClass::get(c"UIPencilInteraction") else {
		return PencilAction::Ignore;
	};
	let property = match kind {
		PencilGesture::DoubleTap => sel!(preferredTapAction),
		PencilGesture::Squeeze => sel!(preferredSqueezeAction),
	};
	if class.class_method(property).is_none() {
		return PencilAction::Ignore;
	}
	// SAFETY: both are class properties returning a
	// `UIPencilPreferredAction` (`NSInteger`); the class answers the one
	// sent (checked above).
	let raw: isize = unsafe {
		match kind {
			PencilGesture::DoubleTap => msg_send![class, preferredTapAction],
			PencilGesture::Squeeze => msg_send![class, preferredSqueezeAction],
		}
	};
	gesture::pencil_action(raw)
}

/// Whether edit menu `menu` offers `command` (one of [`edit_action`]'s):
/// Paste only while the pasteboard holds text or an image.
fn offers(menu: &EditMenu, command: EditCommand) -> bool {
	match command {
		EditCommand::Copy => menu.copy,
		EditCommand::Cut => menu.cut,
		EditCommand::Paste => menu.paste && clipboard::has_content(),
		EditCommand::SelectAll => menu.select_all,
		_ => false,
	}
}

/// The edit command of a standard edit action the view performs.
fn edit_action(action: Sel) -> Option<EditCommand> {
	Some(match action {
		a if a == sel!(copy:) => EditCommand::Copy,
		a if a == sel!(cut:) => EditCommand::Cut,
		a if a == sel!(paste:) => EditCommand::Paste,
		a if a == sel!(selectAll:) => EditCommand::SelectAll,
		_ => return None,
	})
}
