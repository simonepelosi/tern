//! Light-dismiss layers and outside-press listeners: input starting outside
//! a light-dismiss top layer or an owner node registered via
//! [`Document::on_outside_press`].

use crate::{Document, NodeId, top_layer::DismissReason};

/// What an owner runs once input starts outside it: state on the owner, so
/// its captures go with the owner the moment it leaves the document.
struct OnOutside {
	/// Which registration this is, so a replaced one never fires.
	token: u64,
	run:   Box<dyn FnOnce(&mut Document)>,
}

/// The owners listening for input outside them, oldest first, by node and
/// registration only (document state on the root; never a callback).
#[derive(Default)]
struct Outside {
	owners: Vec<(NodeId, u64)>,
	next:   u64,
}

impl Document {
	/// Runs `f` once, the next time input starts outside `owner`: the same
	/// input that light-dismisses popups (a press of any button, finger or pen,
	/// a wheel tick, the start of a scroll, pinch or rotation). Unlike top-layer
	/// presentation it neither promotes `owner` nor stands in that input's way:
	/// the press still reaches what it landed on.
	/// For transient states inside ordinary content (a row's revealed swipe
	/// actions). Registering again replaces `f`; [`Self::end_outside_press`]
	/// or `owner` leaving the document cancels it.
	pub fn on_outside_press(&mut self, owner: NodeId, f: impl FnOnce(&mut Document) + 'static) {
		if !self.contains(owner) {
			return;
		}
		let root = self.root();
		let mut index = self.take_state::<Outside>(root).unwrap_or_default();
		index
			.owners
			.retain(|&(n, _)| n != owner && self.contains(n));
		index.next += 1;
		let token = index.next;
		index.owners.push((owner, token));
		self.set_state(root, index);
		self.set_state(owner, OnOutside { token, run: Box::new(f) });
	}

	/// Cancels `owner`'s [`Self::on_outside_press`] without running it,
	/// dropping what it captured.
	pub fn end_outside_press(&mut self, owner: NodeId) {
		if self.take_state::<OnOutside>(owner).is_none() {
			return;
		}
		let root = self.root();
		if let Some(index) = self.state_mut::<Outside>(root) {
			index.owners.retain(|&(n, _)| n != owner);
		}
	}

	fn listening_outside(&self) -> bool {
		self
			.state::<Outside>(self.root())
			.is_some_and(|o| !o.owners.is_empty())
	}

	/// Runs, once each, the listeners `target` falls outside of (all of them
	/// for input outside the document). True when any ran.
	fn notify_outside(&mut self, target: Option<NodeId>) -> bool {
		let root = self.root();
		let Some(mut index) = self.take_state::<Outside>(root) else {
			return false;
		};
		// Retired owners leave the index here at the latest; their callbacks
		// went with them.
		let mut due = Vec::new();
		index.owners.retain(|&(n, token)| {
			if !self.contains(n) {
				return false;
			}
			let outside = target.is_none_or(|t| !self.inclusive_ancestors(t).any(|a| a == n));
			if outside {
				due.push((n, token));
			}
			!outside
		});
		// Restore the index before running anything: a listener may register
		// (or end) others as it runs.
		self.set_state(root, index);
		let mut ran = false;
		for (owner, token) in due {
			// An earlier listener may have removed or re-registered this one.
			if !self.contains(owner)
				|| self
					.state::<OnOutside>(owner)
					.is_none_or(|o| o.token != token)
			{
				continue;
			}
			if let Some(on) = self.take_state::<OnOutside>(owner) {
				(on.run)(self);
				ran = true;
			}
		}
		ran
	}
}

/// Dismisses the light-dismiss top layers and outside listeners that input at
/// `target` (`None`: outside the document) falls outside of; `target` is only
/// asked for while any are active. Returns whether a handler ran, which may
/// have changed the DOM.
pub(super) fn outside(
	doc: &mut Document,
	target: impl FnOnce(&mut Document) -> Option<NodeId>,
) -> bool {
	if !doc.layers.entries.iter().any(|e| e.light.is_some()) && !doc.listening_outside() {
		return false;
	}
	let target = target(doc);
	let mut ran = false;
	while let Some(root) = doc.light_target(target) {
		// The boundary may belong to a menu containing the frontmost submenu.
		// Consume it before dispatch: the owner may re-arm it in its handler.
		doc.clear_layer_light_dismiss(root);
		doc.dismiss_layer(root, DismissReason::Light);
		ran = true;
		if doc
			.top_layer()
			.is_some_and(|top| doc.inclusive_ancestors(top).any(|n| n == root))
		{
			break;
		}
	}
	// Non-promoting listeners last: layers above them closed first, and the
	// input goes on to its target either way.
	let target = target.filter(|&t| doc.contains(t));
	ran | doc.notify_outside(target)
}

#[cfg(test)]
mod tests {
	use std::{cell::Cell, rc::Rc};

	use crate::{Document, NodeId, Tag};

	fn child(doc: &mut Document) -> NodeId {
		let body = doc.body();
		let n = doc.create(Tag::Div);
		doc.append(body, n);
		n
	}

	#[test]
	fn outside_listeners_drop_captures_with_their_owner_without_any_input() {
		let mut doc = Document::new();
		let owner = child(&mut doc);
		let held = Rc::new(());
		let capture = held.clone();
		doc.on_outside_press(owner, move |_| drop(capture));
		assert_eq!(Rc::strong_count(&held), 2);
		doc.remove(owner);
		assert_eq!(Rc::strong_count(&held), 1, "removing the owner alone dropped the callback");
		// Replacing or ending a registration drops its captures at once too.
		let other = child(&mut doc);
		let first = held.clone();
		doc.on_outside_press(other, move |_| drop(first));
		let fired = Rc::new(Cell::new(0));
		let count = fired.clone();
		doc.on_outside_press(other, move |_| count.set(count.get() + 1));
		assert_eq!(Rc::strong_count(&held), 1);
		assert!(doc.notify_outside(None));
		assert_eq!(fired.get(), 1, "only the latest registration fires");
		assert!(!doc.notify_outside(None), "once");
		let last = held.clone();
		doc.on_outside_press(other, move |_| drop(last));
		doc.end_outside_press(other);
		assert_eq!(Rc::strong_count(&held), 1);
		assert!(!doc.notify_outside(None));
	}

	#[test]
	fn an_earlier_listener_retiring_a_later_owner_keeps_it_from_firing() {
		let mut doc = Document::new();
		let (a, b, inside) = (child(&mut doc), child(&mut doc), child(&mut doc));
		let fired = Rc::new(Cell::new(0));
		doc.on_outside_press(a, move |doc| doc.remove(b));
		let count = fired.clone();
		doc.on_outside_press(b, move |_| count.set(count.get() + 1));
		let count = fired.clone();
		doc.on_outside_press(inside, move |_| count.set(count.get() + 10));
		// Input inside `inside` passes it by; `a` runs and retires `b`.
		assert!(doc.notify_outside(Some(inside)));
		assert_eq!(fired.get(), 0);
		assert!(!doc.contains(b));
		assert!(doc.notify_outside(None));
		assert_eq!(fired.get(), 10, "the listener input fell inside of still waits");
	}
}
