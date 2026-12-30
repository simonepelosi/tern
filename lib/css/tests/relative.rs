//! `:has()` arguments that start with sibling steps (`:has(~ .a + .b)`).

use std::cell::Cell;

use stencil_css::{
	AttrSelector, ParsedSelectorTree, PseudoClass, SelectorMatcher, SelectorTree, parse_selectors,
};

/// One parent (element 0) and a row of children, each with the class its
/// letter names, counting the classes looked up.
struct Row<'a> {
	letters: &'a [u8],
	lookups: Cell<usize>,
}

impl<'a> Row<'a> {
	const fn new(letters: &'a [u8]) -> Self {
		Self { letters, lookups: Cell::new(0) }
	}

	/// Whether child `at` (from 1) matches `selector`.
	fn matches(&self, at: usize, selector: &str) -> bool {
		let selectors = parse_selectors(selector).unwrap();
		SelectorMatcher(self).matches_selector(&selectors[0], at, None)
	}
}

impl SelectorTree for &Row<'_> {
	type Element = usize;

	fn parent(&self, element: usize) -> Option<usize> {
		(element != 0).then_some(0)
	}

	fn children(&self, element: usize) -> impl Iterator<Item = usize> {
		1..if element == 0 {
			self.letters.len() + 1
		} else {
			1
		}
	}

	fn preceding(&self, element: usize) -> impl Iterator<Item = usize> {
		(1..element).rev()
	}

	fn following(&self, element: usize) -> impl Iterator<Item = usize> + Clone {
		element + 1..if element == 0 {
			1
		} else {
			self.letters.len() + 1
		}
	}

	fn is_root(&self, element: usize) -> bool {
		element == 0
	}

	fn is_empty(&self, element: usize) -> bool {
		element != 0
	}

	fn same_type(&self, _: usize, _: usize) -> bool {
		true
	}
}

impl ParsedSelectorTree for &Row<'_> {
	fn is_element(&self, _: usize) -> bool {
		true
	}

	fn has_tag(&self, _: usize, _: &str) -> bool {
		false
	}

	fn has_id(&self, _: usize, _: &str) -> bool {
		false
	}

	fn has_class(&self, element: usize, class: &str) -> bool {
		self.lookups.update(|n| n + 1);
		element != 0 && class.as_bytes() == &self.letters[element - 1..element]
	}

	fn matches_attribute(&self, _: usize, _: &AttrSelector) -> bool {
		false
	}

	fn matches_state(&self, _: usize, _: &PseudoClass) -> bool {
		false
	}
}

/// Whether `steps` (link and letter) match from right after `at`, trying
/// every sibling a `~` may take.
fn follows(row: &[u8], at: usize, steps: &[(char, u8)]) -> bool {
	let Some((&(link, letter), later)) = steps.split_first() else {
		return true;
	};
	let last = if link == '+' { at + 1 } else { row.len() };
	(at + 1..=last.min(row.len())).any(|e| row[e - 1] == letter && follows(row, e, later))
}

/// Every row of up to six siblings agrees with trying each placement: a `+`
/// after a `~` must not settle for the first sibling the `~` finds.
#[test]
fn leading_sibling_steps_match_as_every_placement_tried() {
	let runs: [&[(char, u8)]; 7] = [
		&[('~', b'a')],
		&[('+', b'a'), ('+', b'b')],
		&[('+', b'a'), ('~', b'b')],
		&[('~', b'a'), ('+', b'b')],
		&[('~', b'a'), ('+', b'a'), ('+', b'b')],
		&[('~', b'a'), ('+', b'b'), ('~', b'b'), ('+', b'a')],
		&[('~', b'a'), ('~', b'b'), ('~', b'a')],
	];
	for steps in runs {
		let mut selector = String::from(":has(");
		for &(link, letter) in steps {
			selector.extend([link, '.', char::from(letter)]);
		}
		selector.push(')');
		for len in 1..=6u32 {
			for code in 0..3usize.pow(len) {
				let letters: Vec<u8> = (0..len).map(|i| b"abc"[code / 3usize.pow(i) % 3]).collect();
				let row = Row::new(&letters);
				for at in 1..=letters.len() {
					assert_eq!(
						row.matches(at, &selector),
						follows(&letters, at, steps),
						"{selector} on child {at} of {}",
						String::from_utf8_lossy(&letters),
					);
				}
			}
		}
	}
}

/// A step nothing matches is looked for once along the siblings, not again
/// from each sibling the steps after it match.
#[test]
fn unmatched_sibling_steps_read_the_row_once() {
	let letters = [b'a'; 400];
	for selector in [":has(~ .x ~ .a)", ":has(~ .a ~ .x ~ .a)", ":has(~ .x ~ .a ~ .a)"] {
		let row = Row::new(&letters);
		assert!(!row.matches(1, selector));
		assert!(
			row.lookups.get() <= 2 * letters.len(),
			"{selector} looked up {} classes on {} siblings",
			row.lookups.get(),
			letters.len(),
		);
	}
}
