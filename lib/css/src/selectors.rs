//! Selector model: compound selectors joined by descendant/child/sibling
//! combinators, an optional trailing pseudo-element, and Selectors 4
//! specificity. `:not()`, `:is()` and `:where()` take complex selectors
//! (`:where(table.x th)`), `:has()` relative ones (`:has(> img, + .x, ~ .y)`);
//! `:nth-child(… of S)` takes compounds.
//!
//! Selectors of nested rules ([`nested_selector_list`]) resolve `&` against
//! the enclosing rule's selectors here, so everything downstream sees plain
//! complex selectors.

use std::{
	borrow::Cow,
	cmp::Ordering,
	hash::{Hash, Hasher},
	iter,
	sync::Arc,
};

use parking_lot::Mutex;
use smallvec::SmallVec;

use crate::{
	CssList, CssText, ParseError,
	diagnostic::{ResultAt, Text, reject, unexpected},
	parse::parse_comma_small,
	parser::{CowStr, Parser, Token, parse_nth},
};

/// How a compound relates to the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Combinator {
	/// Whitespace: any ancestor.
	Descendant,
	/// `::part(name)`: the nearest component host exposes this subject.
	Part,
	/// `>`: the parent.
	Child,
	/// `+`: the immediately preceding element sibling.
	NextSibling,
	/// `~`: any preceding element sibling.
	SubsequentSibling,
}

impl Combinator {
	/// Whether the compound before it is tested on a sibling (`+`, `~`)
	/// rather than on an ancestor.
	#[must_use]
	pub const fn is_sibling(self) -> bool {
		matches!(self, Self::NextSibling | Self::SubsequentSibling)
	}
}

/// Attribute selector operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttrOp {
	/// `[name]`.
	Exists,
	/// `[name=value]`.
	Equals,
	/// `[name~=value]` (whitespace-separated word).
	Includes,
	/// `[name|=value]` (exact or `value-` prefix).
	DashMatch,
	/// `[name^=value]`.
	Prefix,
	/// `[name$=value]`.
	Suffix,
	/// `[name*=value]`.
	Substring,
}

/// An attribute selector.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttrSelector {
	/// Attribute name (lowercase).
	pub name:             CssText,
	/// Match operator.
	pub op:               AttrOp,
	/// Operand (empty for [`AttrOp::Exists`]).
	pub value:            CssText,
	/// `i` flag: ASCII case-insensitive value comparison.
	pub case_insensitive: bool,
}

impl AttrSelector {
	/// Whether an attribute value (`None` when absent) satisfies this selector.
	#[must_use]
	pub fn matches(&self, actual: Option<&str>) -> bool {
		let Some(actual) = actual else { return false };
		let (actual, expected) = (actual.as_bytes(), self.value.as_bytes());
		let eq = |a: &[u8]| {
			if self.case_insensitive {
				a.eq_ignore_ascii_case(expected)
			} else {
				a == expected
			}
		};
		let n = expected.len();
		match self.op {
			AttrOp::Exists => true,
			AttrOp::Equals => eq(actual),
			AttrOp::Includes => actual
				.split(u8::is_ascii_whitespace)
				.any(|w| !w.is_empty() && eq(w)),
			AttrOp::DashMatch => {
				eq(actual) || (actual.len() > n && actual[n] == b'-' && eq(&actual[..n]))
			},
			AttrOp::Prefix => n > 0 && actual.len() >= n && eq(&actual[..n]),
			AttrOp::Suffix => n > 0 && actual.len() >= n && eq(&actual[actual.len() - n..]),
			AttrOp::Substring => n > 0 && actual.windows(n).any(eq),
		}
	}
}

/// A supported pseudo-class.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PseudoClass {
	/// The current scope root.
	Scope,
	/// The component stylesheet's host.
	Host,
	/// `:hover`.
	Hover,
	/// `:active`.
	Active,
	/// `:focus`.
	Focus,
	/// `:focus-visible`.
	FocusVisible,
	/// `:focus-within`.
	FocusWithin,
	/// `:first-child`.
	FirstChild,
	/// `:last-child`.
	LastChild,
	/// `:only-child`.
	OnlyChild,
	/// `:nth-child(An+B [of <compound>#]?)`; the list filters which siblings
	/// count (and must match the element itself).
	NthChild(Nth, Option<CssList<Compound>>),
	/// `:nth-last-child(An+B [of <compound>#]?)`, counting from the end.
	NthLastChild(Nth, Option<CssList<Compound>>),
	/// `:nth-of-type(An+B)`; `:first-of-type` is `NthOfType(Nth::FIRST)`.
	NthOfType(Nth),
	/// `:nth-last-of-type(An+B)`; `:last-of-type` is
	/// `NthLastOfType(Nth::FIRST)`.
	NthLastOfType(Nth),
	/// `:root`.
	Root,
	/// `:empty`: no child elements or text (generated content does not count).
	Empty,
	/// `:checked`: the element carries a `checked` attribute.
	Checked,
	/// `:disabled`: the element carries a `disabled` attribute.
	Disabled,
	/// `:-stencil-backdrop-dark`: an element sensing its backdrop
	/// (`-stencil-backdrop-sense: auto`) lies over a dark one (stencil-ui's
	/// `sense` module).
	BackdropDark,
	/// `:-stencil-backdrop-light`: an element sensing its backdrop lies over
	/// a light one; before its first reading neither this nor
	/// `:-stencil-backdrop-dark` matches (stencil-ui's `sense` module).
	BackdropLight,
	/// `:-stencil-backdrop-busy`: an element sensing its backdrop lies over
	/// a busy one, text or detail (stencil-ui's `sense` module).
	BackdropBusy,
	/// `:not(<complex-selector>#)`: none of the listed selectors.
	Not(CssList<Selector>),
	/// `:is(<complex-selector>#)`: any of the listed selectors, each matched
	/// with the element as its subject.
	Is(CssList<Selector>),
	/// `:where(<complex-selector>#)`: `:is()` that adds no specificity.
	Where(CssList<Selector>),
	/// `:has(<relative-selector>#)`: some element related to this one (its
	/// anchor) as an argument says matches it. Each argument's first
	/// combinator links it to the anchor: a descendant (none written), a
	/// child (`>`), the next sibling (`+`) or any later sibling (`~`). Never
	/// inside another `:has()`.
	Has(CssList<Selector>),
}

impl PseudoClass {
	/// Whether matching depends on the element's siblings.
	#[must_use]
	pub fn is_structural(&self) -> bool {
		match self {
			Self::FirstChild
			| Self::LastChild
			| Self::OnlyChild
			| Self::NthChild(..)
			| Self::NthLastChild(..)
			| Self::NthOfType(_)
			| Self::NthLastOfType(_) => true,
			Self::Not(list) | Self::Is(list) | Self::Where(list) | Self::Has(list) => {
				list.iter().any(|s| {
					s.parts.iter().any(|(combinator, c)| {
						combinator.is_sibling() || c.pseudo.iter().any(Self::is_structural)
					})
				})
			},
			_ => false,
		}
	}
}

/// An `An+B` microsyntax value: matches 1-based positions `A*n + B` for some
/// `n >= 0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Nth {
	/// Step `A`.
	pub a: i32,
	/// Offset `B`.
	pub b: i32,
}

impl Nth {
	/// `1` (the first position).
	pub const FIRST: Self = Self { a: 0, b: 1 };

	/// Whether 1-based `index` is selected.
	#[must_use]
	pub const fn matches(self, index: i32) -> bool {
		self.matches_index(index as i64)
	}

	const fn matches_index(self, index: i64) -> bool {
		let a = self.a as i64;
		let diff = index - self.b as i64;
		if a == 0 {
			diff == 0
		} else {
			diff % a == 0 && diff / a >= 0
		}
	}
}

/// The element-only tree seen by selector combinators. Parent and sibling
/// navigation must skip synthetic, text and generated nodes.
pub trait SelectorTree {
	/// Handle for an element in the tree.
	type Element: Copy + Eq;

	/// Immediate element parent.
	fn parent(&self, element: Self::Element) -> Option<Self::Element>;
	/// Whether this element hosts a component with exposed parts.
	fn is_component_host(&self, _: Self::Element) -> bool {
		false
	}
	/// Immediate element children in document order.
	fn children(&self, element: Self::Element) -> impl Iterator<Item = Self::Element>;
	/// Preceding element siblings, nearest first.
	fn preceding(&self, element: Self::Element) -> impl Iterator<Item = Self::Element>;
	/// Following element siblings, nearest first.
	fn following(&self, element: Self::Element) -> impl Iterator<Item = Self::Element> + Clone;
	/// Counts eligible siblings before `element`, reading from the last
	/// sibling when `last` is set.
	fn count_prior_siblings(
		&self,
		element: Self::Element,
		last: bool,
		counts: impl Fn(Self::Element) -> bool,
	) -> usize {
		if last {
			self.following(element).filter(|&s| counts(s)).count()
		} else {
			self.preceding(element).filter(|&s| counts(s)).count()
		}
	}

	/// Whether this element is the document root.
	fn is_root(&self, element: Self::Element) -> bool;
	/// Whether the element has no children that count for `:empty`.
	fn is_empty(&self, element: Self::Element) -> bool;
	/// Whether the elements have the same type, including namespace.
	fn same_type(&self, first: Self::Element, second: Self::Element) -> bool;

	/// Whether the element is the first child.
	fn is_first_child(&self, element: Self::Element) -> bool {
		self.preceding(element).next().is_none()
	}

	/// Whether the element is the last child.
	fn is_last_child(&self, element: Self::Element) -> bool {
		self.following(element).next().is_none()
	}
}

/// Name and state lookup for consumers using parsed, rather than interned,
/// compounds. The adapter supplies the host's namespace and casing rules.
pub trait ParsedSelectorTree: SelectorTree {
	/// Whether the subject is eligible for element selectors.
	fn is_element(&self, element: Self::Element) -> bool;
	/// Whether the host's type name matches.
	fn has_tag(&self, element: Self::Element, tag: &str) -> bool;
	/// Whether the element has this ID.
	fn has_id(&self, element: Self::Element, id: &str) -> bool;
	/// Whether the element has this class.
	fn has_class(&self, element: Self::Element, class: &str) -> bool;
	/// Whether the attribute selector matches under the host's lookup rules.
	fn matches_attribute(&self, element: Self::Element, attr: &AttrSelector) -> bool;
	/// Whether a host-specific state pseudo-class matches.
	fn matches_state(&self, element: Self::Element, state: &PseudoClass) -> bool;
}

/// A compound's host-specific local tests and its shared pseudo predicates.
pub trait SelectorCompound<T: SelectorTree>: Sized {
	/// The arguments of `:is()`, `:not()` and `:where()`.
	type Alternative: SelectorArgument<Self>;
	/// The arguments of `:has()`.
	type Relative: SelectorArgument<Self>;

	/// Tests names, attributes and any state the host has precomputed.
	fn matches_local(&self, tree: &T, element: T::Element) -> bool;
	/// Predicates evaluated by the common matcher.
	fn pseudos<'a>(
		&'a self,
		tree: &'a T,
		element: T::Element,
	) -> impl Iterator<Item = SelectorPseudo<'a, Self, Self::Alternative, Self::Relative>>;
}

/// A borrowed predicate, equally usable by the parsed and compiled forms.
pub enum SelectorPseudo<'a, C, A, R> {
	/// The local test already covered this pseudo-class.
	Local,
	/// An adapter-specific state test not already covered by the local test.
	State(bool),
	/// `:first-child`.
	FirstChild,
	/// `:last-child`.
	LastChild,
	/// `:only-child`.
	OnlyChild,
	/// Formula, reverse direction, and optional `of` filter.
	NthChild(Nth, bool, Option<&'a [C]>),
	/// Formula and reverse direction for `:nth-of-type`.
	NthOfType(Nth, bool),
	/// `:root`.
	Root,
	/// `:empty`.
	Empty,
	/// `:not()`.
	Not(&'a [A]),
	/// `:is()` or `:where()`.
	Is(&'a [A]),
	/// `:has()`.
	Has(&'a [R]),
}

/// A selector argument of `:is()`, `:not()`, `:where()` or `:has()`.
pub trait SelectorArgument<C> {
	/// Compounds left to right with each preceding link.
	fn parts(&self) -> &[(Combinator, C)];

	/// The requested pseudo-element, if any.
	fn pseudo_element(&self) -> Option<PseudoElement> {
		None
	}

	/// Bounds for enumerating the possible subjects of this relative selector.
	fn relative_search(&self) -> RelativeSearch {
		RelativeSearch::new(self.parts(), |_| false)
	}
}

/// Candidate bounds for a relative selector, optionally computed at compile
/// time by the consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RelativeSearch {
	/// Number of leading sibling steps.
	pub span:  usize,
	/// A leading step is `~`; search all eligible following siblings.
	pub far:   bool,
	/// Required depth from the anchor or the eligible sibling, if exact.
	pub depth: Option<usize>,
}

impl RelativeSearch {
	/// Derives search bounds; `open_context` can disable exact-depth pruning
	/// for host predicates whose invalidation is tracked at arbitrary depth.
	#[must_use]
	pub fn new<C>(parts: &[(Combinator, C)], open_context: impl Fn(&C) -> bool) -> Self {
		let span = parts
			.iter()
			.take_while(|(link, _)| link.is_sibling())
			.count();
		let far = parts[..span]
			.iter()
			.any(|(link, _)| *link == Combinator::SubsequentSibling);
		let open = parts
			.iter()
			.any(|(link, c)| *link == Combinator::Descendant || open_context(c));
		let depth = (!open).then(|| {
			parts
				.iter()
				.filter(|(link, _)| *link == Combinator::Child)
				.count()
		});
		Self { span, far, depth }
	}
}

/// The meaning of the first combinator of a selector.
#[derive(Clone, Copy)]
pub enum SelectorScope<E> {
	/// Unanchored document matching.
	Document,
	/// An invalidation subject, whose initial child link requires this root.
	Subject(E),
	/// What follows the leading sibling steps of a `:has()` argument, tested
	/// on an element below this one: every compound stands below it, and the
	/// first link starts at it.
	Below(E),
}

/// Matches selectors right-to-left without allocating or storing tree state.
pub struct SelectorMatcher<T>(pub T);

impl<T: SelectorTree> SelectorMatcher<T> {
	/// Matches a selector with the requested pseudo-element target.
	pub fn matches_selector<S, C>(
		&self,
		selector: &S,
		element: T::Element,
		pseudo_element: Option<PseudoElement>,
	) -> bool
	where
		S: SelectorArgument<C>,
		C: SelectorCompound<T>,
	{
		selector.pseudo_element() == pseudo_element
			&& self.matches(selector.parts(), element, SelectorScope::Document, false)
	}

	/// Matches a selector's originating element. `subject_proven` bypasses
	/// the last compound, when an index has already proved all its predicates.
	pub fn matches<C: SelectorCompound<T>>(
		&self,
		parts: &[(Combinator, C)],
		element: T::Element,
		scope: SelectorScope<T::Element>,
		subject_proven: bool,
	) -> bool {
		let Some(((link, compound), before)) = parts.split_last() else {
			return false;
		};
		if !subject_proven && !self.compound_matches(compound, element) {
			return false;
		}
		let tree = &self.0;
		if before.is_empty() {
			return match (scope, link) {
				(SelectorScope::Subject(root) | SelectorScope::Below(root), Combinator::Child) => {
					tree.parent(element) == Some(root)
				},
				(SelectorScope::Below(top), Combinator::Part) => {
					iter::successors(tree.parent(element), |&at| tree.parent(at))
						.find(|&at| tree.is_component_host(at))
						== Some(top)
				},
				_ => true,
			};
		}
		let test = |e| self.matches(before, e, scope, false);
		let inside = |e| !matches!(scope, SelectorScope::Below(top) if e == top);
		match link {
			Combinator::Child => tree.parent(element).is_some_and(|p| inside(p) && test(p)),
			Combinator::NextSibling => tree.preceding(element).next().is_some_and(test),
			Combinator::SubsequentSibling => tree.preceding(element).any(test),
			Combinator::Part => {
				let mut at = tree.parent(element);
				while let Some(parent) = at.filter(|&p| inside(p)) {
					if tree.is_component_host(parent) {
						return test(parent);
					}
					at = tree.parent(parent);
				}
				false
			},
			Combinator::Descendant => {
				let mut at = tree.parent(element);
				while let Some(parent) = at.filter(|&p| inside(p)) {
					if test(parent) {
						return true;
					}
					at = tree.parent(parent);
				}
				false
			},
		}
	}

	/// Tests one compound without a surrounding combinator.
	pub fn compound_matches<C: SelectorCompound<T>>(
		&self,
		compound: &C,
		element: T::Element,
	) -> bool {
		let tree = &self.0;
		compound.matches_local(tree, element)
			&& compound.pseudos(tree, element).all(|pseudo| match pseudo {
				SelectorPseudo::Local => true,
				SelectorPseudo::State(matched) => matched,
				SelectorPseudo::FirstChild => tree.is_first_child(element),
				SelectorPseudo::LastChild => tree.is_last_child(element),
				SelectorPseudo::OnlyChild => {
					tree.is_first_child(element) && tree.is_last_child(element)
				},
				SelectorPseudo::NthChild(nth, last, of) => {
					let counts =
						|s| of.is_none_or(|list| list.iter().any(|c| self.compound_matches(c, s)));
					counts(element) && nth.matches_index(self.index(element, last, counts))
				},
				SelectorPseudo::NthOfType(nth, last) => {
					nth.matches_index(self.index(element, last, |s| tree.same_type(element, s)))
				},
				SelectorPseudo::Root => tree.is_root(element),
				SelectorPseudo::Empty => tree.is_empty(element),
				SelectorPseudo::Not(list) => !list
					.iter()
					.any(|s| self.matches_selector::<_, C>(s, element, None)),
				SelectorPseudo::Is(list) => list
					.iter()
					.any(|s| self.matches_selector::<_, C>(s, element, None)),
				SelectorPseudo::Has(list) => list.iter().any(|s| self.has::<C>(s, element)),
			})
	}

	fn index(&self, element: T::Element, last: bool, counts: impl Fn(T::Element) -> bool) -> i64 {
		let n = self.0.count_prior_siblings(element, last, counts);
		i64::try_from(n).unwrap_or(i64::MAX - 1) + 1
	}

	/// Whether `test` passes for a later sibling of `anchor` that `run`, the
	/// sibling steps a `:has()` argument starts with, can end at.
	///
	/// The siblings are read forward. A `~` may skip any number of them, so
	/// the first place the steps before it match leaves the most to those
	/// after it, and no other is tried: the cost is the siblings times the
	/// steps.
	pub fn any_sibling_end<C: SelectorCompound<T>>(
		&self,
		mut run: &[(Combinator, C)],
		anchor: T::Element,
		mut test: impl FnMut(T::Element) -> bool,
	) -> bool {
		let mut rest = self.0.following(anchor);
		while let Some(((link, _), adjacent)) = run.split_first() {
			// A step and the `+` ones tied to it match consecutive siblings.
			let tied = adjacent
				.iter()
				.take_while(|(link, _)| *link == Combinator::NextSibling)
				.count();
			let (chain, later) = run.split_at(1 + tied);
			loop {
				let mut at = rest.clone();
				let end = chain.iter().try_fold(anchor, |_, (_, compound)| {
					at.next().filter(|&e| self.compound_matches(compound, e))
				});
				if let Some(end) = end {
					if !later.is_empty() {
						rest = at;
						break;
					}
					if test(end) {
						return true;
					}
				}
				// Only the first step can be a `+`: it starts right after the
				// anchor or nowhere.
				if *link == Combinator::NextSibling || rest.next().is_none() {
					return false;
				}
			}
			run = later;
		}
		false
	}

	fn has<C: SelectorCompound<T>>(
		&self,
		arg: &impl SelectorArgument<C>,
		anchor: T::Element,
	) -> bool {
		let parts = arg.parts();
		if parts.is_empty() || arg.pseudo_element().is_some() {
			return false;
		}
		let RelativeSearch { span, depth, .. } = arg.relative_search();
		let (run, below) = parts.split_at(span);
		let under = |top| {
			let test = |e| self.matches(below, e, SelectorScope::Below(top), false);
			below.is_empty() || self.search_subtree(top, false, depth, 16, &test)
		};
		if run.is_empty() {
			under(anchor)
		} else {
			self.any_sibling_end(run, anchor, under)
		}
	}

	fn search_subtree(
		&self,
		top: T::Element,
		include_top: bool,
		depth: Option<usize>,
		frames: usize,
		test: &impl Fn(T::Element) -> bool,
	) -> bool {
		if include_top && depth.is_none_or(|d| d == 0) && test(top) {
			return true;
		}
		if depth == Some(0) {
			return false;
		}
		if frames == 0 {
			return self.search_deep(top, depth, test);
		}
		self
			.0
			.children(top)
			.any(|child| self.search_subtree(child, true, depth.map(|d| d - 1), frames - 1, test))
	}

	/// Beyond the shallow limit, store child iterators on the heap rather
	/// than overflowing the call stack or rediscovering each sibling's
	/// position. Each visited child list is scanned once.
	fn search_deep(
		&self,
		top: T::Element,
		depth: Option<usize>,
		test: &impl Fn(T::Element) -> bool,
	) -> bool {
		let tree = &self.0;
		let mut stack = Vec::new();
		let mut children = tree.children(top).peekable();
		loop {
			let level = stack.len() + 1;
			if let Some(element) = children.next() {
				if depth.is_none_or(|d| d == level) && test(element) {
					return true;
				}
				if depth.is_none_or(|d| level < d) {
					let mut nested = tree.children(element).peekable();
					if nested.peek().is_some() {
						stack.push(children);
						children = nested;
					}
				}
			} else if let Some(parent_children) = stack.pop() {
				children = parent_children;
			} else {
				return false;
			}
		}
	}
}

impl<T: ParsedSelectorTree> SelectorCompound<T> for Compound {
	type Alternative = Selector;
	type Relative = Selector;

	fn matches_local(&self, tree: &T, element: T::Element) -> bool {
		tree.is_element(element)
			&& self
				.tag
				.as_deref()
				.is_none_or(|tag| tree.has_tag(element, tag))
			&& self.id.as_deref().is_none_or(|id| tree.has_id(element, id))
			&& self
				.classes
				.iter()
				.all(|class| tree.has_class(element, class))
			&& self
				.attrs
				.iter()
				.all(|attr| tree.matches_attribute(element, attr))
	}

	fn pseudos<'a>(
		&'a self,
		tree: &'a T,
		element: T::Element,
	) -> impl Iterator<Item = SelectorPseudo<'a, Self, Selector, Selector>> {
		self.pseudo.iter().map(move |pseudo| match pseudo {
			PseudoClass::FirstChild => SelectorPseudo::FirstChild,
			PseudoClass::LastChild => SelectorPseudo::LastChild,
			PseudoClass::OnlyChild => SelectorPseudo::OnlyChild,
			PseudoClass::NthChild(nth, of) | PseudoClass::NthLastChild(nth, of) => {
				SelectorPseudo::NthChild(
					*nth,
					matches!(pseudo, PseudoClass::NthLastChild(..)),
					of.as_deref(),
				)
			},
			PseudoClass::NthOfType(nth) | PseudoClass::NthLastOfType(nth) => {
				SelectorPseudo::NthOfType(*nth, matches!(pseudo, PseudoClass::NthLastOfType(_)))
			},
			PseudoClass::Root => SelectorPseudo::Root,
			PseudoClass::Empty => SelectorPseudo::Empty,
			PseudoClass::Not(list) => SelectorPseudo::Not(list),
			PseudoClass::Is(list) | PseudoClass::Where(list) => SelectorPseudo::Is(list),
			PseudoClass::Has(list) => SelectorPseudo::Has(list),
			_ => SelectorPseudo::State(tree.matches_state(element, pseudo)),
		})
	}
}

impl SelectorArgument<Compound> for Selector {
	fn parts(&self) -> &[(Combinator, Compound)] {
		&self.parts
	}

	fn pseudo_element(&self) -> Option<PseudoElement> {
		self.pseudo_element
	}
}

/// A supported pseudo-element.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PseudoElement {
	/// `::before`.
	Before,
	/// `::after`.
	After,
	/// `::placeholder`.
	Placeholder,
	/// `::selection`.
	Selection,
	/// `::marker`.
	Marker,
	/// `::-webkit-scrollbar`.
	WebkitScrollbar,
	/// `::spelling-error`: the words a text field's spell checker marks.
	SpellingError,
	/// `::highlight(name)`: the text of a custom highlight.
	Highlight(HighlightName),
}

/// A custom highlight's case-sensitive name. A compiled selector's literal
/// and a run-time range's interned name match by spelling.
#[derive(Clone, Copy, Debug, Eq)]
pub struct HighlightName(HighlightSpelling);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HighlightSpelling {
	Static(&'static str),
	Interned(u32),
}

/// Interned highlight names, by id (a document names few).
static HIGHLIGHTS: Mutex<Vec<Arc<str>>> = Mutex::new(Vec::new());

impl HighlightName {
	/// A literal highlight name, without touching the intern table.
	#[must_use]
	pub const fn from_static(name: &'static str) -> Self {
		Self(HighlightSpelling::Static(name))
	}

	/// Interns highlight `name` (case-sensitive, like every custom ident).
	///
	/// # Panics
	/// When more than `u32::MAX` names were interned.
	#[must_use]
	pub fn new(name: &str) -> Self {
		let mut names = HIGHLIGHTS.lock();
		let at = names.iter().position(|n| **n == *name).unwrap_or_else(|| {
			names.push(Arc::from(name));
			names.len() - 1
		});
		let id = u32::try_from(at).expect("fewer than 2^32 highlight names");
		Self(HighlightSpelling::Interned(id))
	}

	/// The name.
	#[must_use]
	pub fn name(self) -> Arc<str> {
		match self.0 {
			HighlightSpelling::Static(name) => Arc::from(name),
			HighlightSpelling::Interned(id) => Arc::clone(&HIGHLIGHTS.lock()[id as usize]),
		}
	}

	/// Borrow literals directly and release the intern table before calling `f`.
	pub(crate) fn with_name<R>(self, f: impl FnOnce(&str) -> R) -> R {
		match self.0 {
			HighlightSpelling::Static(name) => f(name),
			HighlightSpelling::Interned(_) => f(&self.name()),
		}
	}
}

impl PartialEq for HighlightName {
	fn eq(&self, other: &Self) -> bool {
		match (self.0, other.0) {
			(HighlightSpelling::Interned(a), HighlightSpelling::Interned(b)) => a == b,
			_ => self.cmp(other).is_eq(),
		}
	}
}

impl Ord for HighlightName {
	fn cmp(&self, other: &Self) -> Ordering {
		self.with_name(|a| other.with_name(|b| a.cmp(b)))
	}
}

impl PartialOrd for HighlightName {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

impl Hash for HighlightName {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.with_name(|name| name.hash(state));
	}
}

// Interning is process-local: transmit the spelling, not the table index.
#[cfg(feature = "serde")]
impl serde::Serialize for HighlightName {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.with_name(|name| serializer.serialize_str(name))
	}
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for HighlightName {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let name = <String as serde::Deserialize>::deserialize(deserializer)?;
		Ok(Self::new(&name))
	}
}

/// A compound selector (no combinators). All empty means `*`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Compound {
	/// Type selector (lowercase), `None` for `*` or none.
	pub tag:     Option<CssText>,
	/// `#id`.
	pub id:      Option<CssText>,
	/// `.class` list.
	pub classes: CssList<CssText>,
	/// Attribute selectors.
	pub attrs:   CssList<AttrSelector>,
	/// Pseudo-classes.
	pub pseudo:  CssList<PseudoClass>,
}

impl Compound {
	/// Bytes in the buffers cloned when nesting copies this compound.
	fn payload(&self) -> usize {
		let mut bytes = self
			.tag
			.iter()
			.chain(self.id.iter())
			.map(|s| s.len())
			.sum::<usize>();
		bytes += size_of_val(&*self.classes) + size_of_val(&*self.attrs) + size_of_val(&*self.pseudo);
		bytes += self.classes.iter().map(|s| s.len()).sum::<usize>();
		bytes += self
			.attrs
			.iter()
			.map(|a| a.name.len() + a.value.len())
			.sum::<usize>();
		for pseudo in &self.pseudo {
			match pseudo {
				PseudoClass::Is(args)
				| PseudoClass::Not(args)
				| PseudoClass::Where(args)
				| PseudoClass::Has(args) => {
					bytes += size_of_val(&**args);
					for arg in args {
						bytes += size_of_val(&*arg.parts) + part_payload(&arg.parts);
					}
				},
				PseudoClass::NthChild(_, Some(of)) | PseudoClass::NthLastChild(_, Some(of)) => {
					bytes += size_of_val(&**of) + of.iter().map(Self::payload).sum::<usize>();
				},
				_ => {},
			}
		}
		bytes
	}

	/// Selectors 4 specificity as `(ids, classes, types)`.
	#[must_use]
	pub fn specificity(&self) -> (u32, u32, u32) {
		let mut a = u32::from(self.id.is_some());
		let mut b = count(self.classes.len()) + count(self.attrs.len());
		let mut c = u32::from(self.tag.is_some());
		for p in &self.pseudo {
			let (na, nb, nc) = match p {
				// The most specific argument's.
				PseudoClass::Not(args) | PseudoClass::Is(args) | PseudoClass::Has(args) => args
					.iter()
					.map(|s| unpack(s.specificity))
					.max()
					.unwrap_or((0, 0, 0)),
				PseudoClass::Where(_) => (0, 0, 0),
				PseudoClass::NthChild(_, of) | PseudoClass::NthLastChild(_, of) => add(
					(0, 1, 0),
					of.as_ref()
						.and_then(|list| list.iter().map(Self::specificity).max())
						.unwrap_or((0, 0, 0)),
				),
				_ => (0, 1, 0),
			};
			a += na;
			b += nb;
			c += nc;
		}
		(a, b, c)
	}

	/// Whether this compound has no constraints (`*`).
	#[must_use]
	pub const fn is_universal(&self) -> bool {
		self.tag.is_none()
			&& self.id.is_none()
			&& self.classes.is_empty()
			&& self.attrs.is_empty()
			&& self.pseudo.is_empty()
	}
}

/// Adds two `(ids, classes, types)` specificities.
const fn add((a, b, c): (u32, u32, u32), (x, y, z): (u32, u32, u32)) -> (u32, u32, u32) {
	(a + x, b + y, c + z)
}

/// Unpacks [`pack_specificity`].
const fn unpack(packed: u32) -> (u32, u32, u32) {
	(packed >> 20, (packed >> 10) & 1023, packed & 1023)
}

/// Saturating `usize` to `u32`.
fn count(n: usize) -> u32 {
	u32::try_from(n).unwrap_or(u32::MAX)
}

/// A complex selector.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Selector {
	/// Compounds left to right; each carries the combinator linking it to the
	/// previous compound. The first entry's links a `:has()` argument to its
	/// anchor; anywhere else it is meaningless and is
	/// [`Combinator::Descendant`].
	pub parts:          CssList<(Combinator, Compound)>,
	/// Pseudo-element applying to the last compound.
	pub pseudo_element: Option<PseudoElement>,
	/// Packed specificity `a << 20 | b << 10 | c` (each saturating at 1023);
	/// compare as integers.
	pub specificity:    u32,
}

impl Selector {
	/// The rightmost compound (the subject).
	#[must_use]
	pub fn subject(&self) -> &Compound {
		&self.parts[self.parts.len() - 1].1
	}
}

/// Packs `(a, b, c)` specificity into one comparable integer.
#[must_use]
pub fn pack_specificity((a, b, c): (u32, u32, u32)) -> u32 {
	(a.min(1023) << 20) | (b.min(1023) << 10) | c.min(1023)
}

/// Parses a selector list such as `button, .tool` (for `closest()`-style
/// queries).
///
/// # Errors
/// Returns the first syntax error.
pub fn parse_selectors(src: &str) -> Result<Vec<Selector>, ParseError> {
	let mut input = Parser::new(src);
	input
		.parse_entirely(selector_list)
		.map_err(|e| ParseError::from_css("<selector>", 1, 1, &e))
}

/// Parses a comma-separated selector list.
pub fn selector_list<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Vec<Selector>> {
	input.parse_comma_separated(|i| {
		let draft = draft(i, Place::Plain)?;
		let specificity = pack_specificity(draft.own_specificity());
		Ok(Selector { parts: draft.parts.into(), pseudo_element: draft.pseudo_element, specificity })
	})
}

/// Parses a nested rule's selector list against `parents`, the enclosing
/// rule's selectors, as CSS Nesting reads it: `&` is the parent (`&.on`,
/// `.ctx &`, `& + &`), a selector without one is relative to it (`.x` is
/// `& .x`, `> .x` is `& > .x`, `~ .x` is `& ~ .x`).
///
/// Each `&` expands to every parent selector in turn (a selector with two
/// `&` under two parents yields four). Specificity follows the spec rather
/// than the expansion: each `&` counts as the most specific parent, as
/// `:is(<parents>)` would. Matching follows the expansion, which differs from
/// `:is()` only when `&` stands after a combinator for a parent of several
/// compounds (`.ctx &` under `.a .b` requires `.ctx` above `.a`).
///
/// # Errors
/// Syntax errors; a parent with a pseudo-element (`&` cannot stand for one);
/// a selector that starts with a combinator and also holds `&`; a list
/// whose expanded selectors would exceed the nesting budget.
pub fn nested_selector_list<'i>(
	input: &mut Parser<'i>,
	parents: &[Selector],
) -> ResultAt<'i, Vec<Selector>> {
	if parents.iter().any(|p| p.pseudo_element.is_some()) {
		return reject!("error.rules_cannot_nest_inside_a_pseudo_element_s");
	}
	// Even one parent can be expensive to copy. Validate the whole list before
	// expanding any draft, keeping the common single draft on the stack.
	let drafts = parse_comma_small::<Draft, 1>(input, |i| draft(i, Place::Nested))?;
	// Each explicit (or implied) `&` independently chooses a parent. Count
	// compounds too: a few very long selectors can cost more than a wide list.
	let parent_parts: usize = parents.iter().map(|p| p.parts.len()).sum();
	let parent_bytes = parents
		.iter()
		.map(|p| part_payload(&p.parts))
		.sum::<usize>();
	let mut bytes_left = 64usize << 20;
	let mut selectors_left = 1usize << 17;
	let mut parts_left = 1usize << 19;
	for draft in &drafts {
		draft.validate_nested()?;
		let amps = draft.amps.len().max(1);
		let mut copies = 1usize;
		for _ in 0..amps {
			copies = copies.saturating_mul(parents.len());
			if copies > selectors_left {
				return reject!("error.nested_selector_expansion_too_large");
			}
		}
		let own = draft.parts.len() - draft.amps.len();
		let per_parent = copies.checked_div(parents.len()).unwrap_or_default();
		let parts = copies
			.saturating_mul(own)
			.saturating_add(per_parent.saturating_mul(amps).saturating_mul(parent_parts));
		let bytes = copies
			.saturating_mul(part_payload(&draft.parts))
			.saturating_add(per_parent.saturating_mul(amps).saturating_mul(parent_bytes));
		if parts > parts_left || bytes > bytes_left {
			return reject!("error.nested_selector_expansion_too_large");
		}
		selectors_left -= copies;
		parts_left -= parts;
		bytes_left -= bytes;
	}
	let amp = unpack(parents.iter().map(|p| p.specificity).max().unwrap_or(0));
	// Conflicting types and IDs can discard every parent/draft combination.
	let mut out = Vec::new();
	for draft in drafts {
		draft.nest(parents, amp, &mut out);
	}
	Ok(out)
}

fn part_payload(parts: &[(Combinator, Compound)]) -> usize {
	parts.iter().map(|(_, c)| c.payload()).sum()
}

/// Where a selector stands, which decides what it may hold.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
	/// A rule's selector, or an argument outside `:has()`.
	Plain,
	/// A nested rule's selector: `&` and a leading combinator.
	Nested,
	/// A `:has()` argument: a leading combinator linking it to the anchor.
	Has,
	/// An argument inside a `:has()` argument (`:has(:is(…))`).
	InHas,
}

impl Place {
	/// Whether a combinator may lead the selector.
	const fn leads(self) -> bool {
		matches!(self, Self::Nested | Self::Has)
	}

	/// Whether `:has()` may stand in it: anywhere but within a `:has()`.
	const fn allows_has(self) -> bool {
		matches!(self, Self::Plain | Self::Nested)
	}

	/// Where the arguments of a functional pseudo-class in it (`:is()`,
	/// `of S`) stand.
	const fn argument(self) -> Self {
		if self.allows_has() {
			Self::Plain
		} else {
			Self::InHas
		}
	}
}

/// A complex selector as written, before `&` is resolved: compounds with the
/// combinator before each, indices of compounds holding `&`, a leading
/// combinator (`> .x` in a nested rule) and the trailing pseudo-element.
struct Draft {
	/// Combinator before the first compound (relative nested selectors).
	leading:        Option<Combinator>,
	/// Compounds left to right as in [`Selector::parts`].
	parts:          Vec<(Combinator, Compound)>,
	/// Indices into [`Self::parts`] that held `&` (empty outside nesting).
	amps:           SmallVec<[usize; 2]>,
	/// Pseudo-element applying to the last compound.
	pseudo_element: Option<PseudoElement>,
}

impl Draft {
	/// Specificity of what is written, `&` counting for nothing.
	fn own_specificity(&self) -> (u32, u32, u32) {
		let own = self.parts.iter().fold((0, 0, 0), |sum, (link, compound)| {
			let (a, b, c) = compound.specificity();
			// The lowered [part~=name] represents a pseudo-element, not an
			// attribute.
			add(
				sum,
				if *link == Combinator::Part {
					(a, b - 1, c + 1)
				} else {
					(a, b, c)
				},
			)
		});
		add(own, (0, 0, u32::from(self.pseudo_element.is_some())))
	}

	/// Checks that a nested selector does not combine a leading combinator
	/// with `&`.
	fn validate_nested<'i>(&self) -> ResultAt<'i, ()> {
		if !self.amps.is_empty() && self.leading.is_some() {
			return reject!("error.a_nested_selector_starting_with_a_combinator_cannot");
		}
		Ok(())
	}

	/// Pushes this selector resolved against `parents` (`amp`: what one `&`
	/// counts) onto `out`.
	fn nest(self, parents: &[Selector], amp: (u32, u32, u32), out: &mut Vec<Selector>) {
		let amps = count(self.amps.len());
		let mut specificity = self.own_specificity();
		for _ in 0..amps.max(1) {
			specificity = add(specificity, amp);
		}
		let specificity = pack_specificity(specificity);
		// Fast path for the common single-parent nesting case (e.g. `&:hover`,
		// `&.active`, `> .child`): avoid intermediate `partial`/`next` Vecs and
		// move `self.parts` without cloning its compounds.
		if let [parent] = parents {
			if amps == 0 {
				let mut parts = Vec::with_capacity(parent.parts.len() + self.parts.len());
				parts.extend_from_slice(&parent.parts);
				for (i, (combinator, compound)) in self.parts.into_iter().enumerate() {
					let combinator = match self.leading {
						Some(leading) if i == 0 => leading,
						_ => combinator,
					};
					parts.push((combinator, compound));
				}
				out.push(Selector {
					parts: parts.into(),
					pseudo_element: self.pseudo_element,
					specificity,
				});
				return;
			}
			let mut parts = Vec::with_capacity(
				self.parts.len() - self.amps.len() + parent.parts.len() * self.amps.len(),
			);
			let mut indices = self.amps.iter().copied().peekable();
			for (i, (combinator, compound)) in self.parts.into_iter().enumerate() {
				if indices.next_if_eq(&i).is_none() {
					parts.push((combinator, compound));
				} else if !splice_into(&mut parts, combinator, &parent.parts, Cow::Owned(compound)) {
					return;
				}
			}
			out.push(Selector {
				parts: parts.into(),
				pseudo_element: self.pseudo_element,
				specificity,
			});
			return;
		}
		let mut partial: Vec<Vec<(Combinator, Compound)>> = if amps == 0 {
			// No `&`: the selector is relative to the parent.
			parents.iter().map(|p| p.parts.to_vec()).collect()
		} else {
			vec![Vec::new()]
		};
		let mut amp_indices = self.amps.iter().copied().peekable();
		for (i, (combinator, compound)) in self.parts.into_iter().enumerate() {
			let combinator = match self.leading {
				Some(leading) if i == 0 => leading,
				_ => combinator,
			};
			if amp_indices.next_if_eq(&i).is_none() {
				for parts in &mut partial {
					parts.push((combinator, compound.clone()));
				}
				continue;
			}
			let mut next = Vec::with_capacity(partial.len() * parents.len());
			for parts in &partial {
				for parent in parents {
					if let Some(spliced) = splice(parts, combinator, &parent.parts, &compound) {
						next.push(spliced);
					}
				}
			}
			partial = next;
		}
		out.extend(partial.into_iter().map(|parts| Selector {
			parts: parts.into(),
			pseudo_element: self.pseudo_element,
			specificity,
		}));
	}
}

/// Appends a parent selector standing for `&` onto `out`: the parent's first
/// compound takes `combinator`, and its subject also gets `extra` (what is
/// written next to `&`). Returns `false` when the subject and `extra` exclude
/// each other (two different types or ids): that expansion never matches.
fn splice_into(
	out: &mut Vec<(Combinator, Compound)>,
	combinator: Combinator,
	parent: &[(Combinator, Compound)],
	extra: Cow<'_, Compound>,
) -> bool {
	let Some(((last_c, last_compound), init)) = parent.split_last() else {
		return true;
	};
	for (i, (c, compound)) in init.iter().enumerate() {
		let c = if i == 0 { combinator } else { *c };
		out.push((c, compound.clone()));
	}
	let c = if init.is_empty() { combinator } else { *last_c };
	let mut subject = last_compound.clone();
	for (mine, theirs) in [(&subject.tag, &extra.tag), (&subject.id, &extra.id)] {
		if let (Some(a), Some(b)) = (mine, theirs)
			&& a != b
		{
			return false;
		}
	}
	match extra {
		Cow::Owned(extra) => {
			if subject.tag.is_none() {
				subject.tag = extra.tag;
			}
			if subject.id.is_none() {
				subject.id = extra.id;
			}
			extend_list_owned(&mut subject.classes, extra.classes);
			extend_list_owned(&mut subject.attrs, extra.attrs);
			extend_list_owned(&mut subject.pseudo, extra.pseudo);
		},
		Cow::Borrowed(extra) => {
			if subject.tag.is_none() {
				subject.tag.clone_from(&extra.tag);
			}
			if subject.id.is_none() {
				subject.id.clone_from(&extra.id);
			}
			if !extra.classes.is_empty() {
				subject.classes.extend(extra.classes.iter().cloned());
			}
			if !extra.attrs.is_empty() {
				subject.attrs.extend(extra.attrs.iter().cloned());
			}
			if !extra.pseudo.is_empty() {
				subject.pseudo.extend(extra.pseudo.iter().cloned());
			}
		},
	}
	out.push((c, subject));
	true
}

fn extend_list_owned<T: Clone>(dst: &mut CssList<T>, src: CssList<T>) {
	if src.is_empty() {
		return;
	}
	if dst.is_empty() {
		*dst = src;
	} else {
		dst.extend(src.into_vec());
	}
}

/// `parts` followed by a parent selector standing for `&`: the parent's
/// first compound takes `combinator`, its subject also gets `extra` (what is
/// written next to `&`). `None` when the subject and `extra` exclude each
/// other (two different types or ids): that expansion never matches.
fn splice(
	parts: &[(Combinator, Compound)],
	combinator: Combinator,
	parent: &[(Combinator, Compound)],
	extra: &Compound,
) -> Option<Vec<(Combinator, Compound)>> {
	let mut out = Vec::with_capacity(parts.len() + parent.len());
	out.extend_from_slice(parts);
	splice_into(&mut out, combinator, parent, Cow::Borrowed(extra)).then_some(out)
}

/// Parses one complex selector standing at `place`.
fn draft<'i>(input: &mut Parser<'i>, place: Place) -> ResultAt<'i, Draft> {
	input.skip_whitespace();
	let leading = if place.leads() {
		input
			.try_parse(|i| {
				let token = i.next()?.clone();
				match token {
					Token::Delim('>') => Ok(Combinator::Child),
					Token::Delim('+') => Ok(Combinator::NextSibling),
					Token::Delim('~') => Ok(Combinator::SubsequentSibling),
					t => unexpected(t),
				}
			})
			.ok()
	} else {
		None
	};
	input.skip_whitespace();
	let mut parts = Vec::new();
	let mut amps = SmallVec::new();
	let mut combinator = Combinator::Descendant;
	let mut pseudo_element = None;
	loop {
		let mut amp = false;
		let (host, pe, part) = compound(input, place, &mut amp)?;
		if amp {
			amps.push(parts.len());
		}
		parts.push((combinator, host));
		if let Some(name) = part {
			let mut subject = Compound::default();
			subject.attrs.push(AttrSelector {
				name:             CssText::Static("part"),
				op:               AttrOp::Includes,
				value:            name.into(),
				case_insensitive: false,
			});
			if !input.is_exhausted() {
				let (suffix, pe, nested) = compound(input, place, &mut false)?;
				if pe.is_some()
					|| nested.is_some()
					|| suffix.tag.is_some()
					|| suffix.id.is_some()
					|| !suffix.attrs.is_empty()
					|| !suffix.classes.is_empty()
				{
					return reject!("error.a_pseudo_element_must_end_the_selector");
				}
				subject.pseudo = suffix.pseudo;
			}
			input.expect_exhausted()?;
			parts.push((Combinator::Part, subject));
			break;
		}
		if pe.is_some() {
			pseudo_element = pe;
			input.skip_whitespace();
			if !input.is_exhausted() {
				return reject!("error.a_pseudo_element_must_end_the_selector");
			}
			break;
		}
		let mut saw_whitespace = false;
		let mut next = None;
		loop {
			let state = input.state();
			let token = input.next_including_whitespace_owned().ok();
			match token {
				Some(Token::WhiteSpace(_)) => saw_whitespace = true,
				Some(Token::Delim('>')) => {
					next = Some(Combinator::Child);
					input.skip_whitespace();
					break;
				},
				Some(Token::Delim('+')) => {
					next = Some(Combinator::NextSibling);
					input.skip_whitespace();
					break;
				},
				Some(Token::Delim('~')) => {
					next = Some(Combinator::SubsequentSibling);
					input.skip_whitespace();
					break;
				},
				None => {
					input.reset(&state);
					break;
				},
				Some(_) => {
					input.reset(&state);
					if saw_whitespace {
						next = Some(Combinator::Descendant);
					}
					break;
				},
			}
		}
		match next {
			Some(c) => combinator = c,
			None if input.is_exhausted() => break,
			None => {
				let token = input.next_owned()?;
				return unexpected(token);
			},
		}
	}
	Ok(Draft { leading, parts, amps, pseudo_element })
}

/// Maps a pseudo-element name.
fn pseudo_element_named(name: &str) -> Option<PseudoElement> {
	Some(match name {
		"before" => PseudoElement::Before,
		"after" => PseudoElement::After,
		"placeholder" => PseudoElement::Placeholder,
		"selection" => PseudoElement::Selection,
		"marker" => PseudoElement::Marker,
		"-webkit-scrollbar" => PseudoElement::WebkitScrollbar,
		"spelling-error" => PseudoElement::SpellingError,
		_ => return None,
	})
}

/// Parses a compound selector standing at `place` and an optional trailing
/// pseudo-element; sets `amp` when `&` stands in it (only a nested rule's
/// selector may hold one).
fn compound<'i>(
	input: &mut Parser<'i>,
	place: Place,
	amp: &mut bool,
) -> ResultAt<'i, (Compound, Option<PseudoElement>, Option<String>)> {
	let mut out = Compound::default();
	let mut any = false;
	let mut pseudo_element = None;
	loop {
		let state = input.state();
		let Ok(token) = input.next_including_whitespace_owned() else {
			break;
		};
		match token {
			Token::Ident(name) if !any => out.tag = Some(name.to_ascii_lowercase().into()),
			Token::Delim('*') if !any => {},
			Token::Delim('&') if place == Place::Nested => *amp = true,
			Token::Delim('&') => {
				return reject!("error.nesting_selector_outside_nested_rule");
			},
			Token::IDHash(id) => {
				let id = Some(id.to_string().into());
				if out.id.is_none() {
					out.id = id;
				} else {
					// #a#b is equivalent to #a:is(#b), including specificity.
					let extra = Compound { id, ..Compound::default() };
					out.pseudo.push(PseudoClass::Is(CssList::from([Selector {
						parts:          CssList::from([(Combinator::Descendant, extra)]),
						pseudo_element: None,
						specificity:    pack_specificity((1, 0, 0)),
					}])));
				}
			},
			Token::Delim('.') => {
				let class = input.next_including_whitespace_owned()?;
				match class {
					Token::Ident(c) => out.classes.push(c.into_owned().into()),
					t => return unexpected(t),
				}
			},
			Token::SquareBracketBlock => out.attrs.push(input.parse_nested_block(attribute)?),
			Token::Colon => {
				let next = input.next_including_whitespace_owned()?;
				match next {
					Token::Colon => {
						let pe = match input.next_owned()? {
							Token::Ident(name) => {
								let mut buf = [0u8; 64];
								match crate::ascii_lower(&name, &mut buf).and_then(pseudo_element_named) {
									Some(pe) => pe,
									None => {
										return reject!(
											"error.unsupported_pseudo_element",
											name = Text::Lowercase(name),
										);
									},
								}
							},
							Token::Function(name) if name.eq_ignore_ascii_case("part") => {
								let name = input.parse_nested_block(|i| {
									let name = i.expect_ident()?.to_string();
									i.expect_exhausted()?;
									Ok(name)
								})?;
								return Ok((out, None, Some(name)));
							},
							Token::Function(name) if name.eq_ignore_ascii_case("highlight") => {
								let name = input.parse_nested_block(|i| {
									let name = i.expect_ident()?.clone();
									i.expect_exhausted()?;
									Ok(HighlightName::new(&name))
								})?;
								PseudoElement::Highlight(name)
							},
							t => return unexpected(t),
						};
						pseudo_element = Some(pe);
						any = true;
						break;
					},
					Token::Ident(name) => {
						let mut buf = [0u8; 64];
						let lower = crate::ascii_lower(&name, &mut buf);
						if matches!(lower, Some("before" | "after")) {
							pseudo_element = lower.and_then(pseudo_element_named);
							any = true;
							break;
						}
						out.pseudo.push(match lower {
							Some("hover") => PseudoClass::Hover,
							Some("active") => PseudoClass::Active,
							Some("focus") => PseudoClass::Focus,
							Some("focus-visible") => PseudoClass::FocusVisible,
							Some("focus-within") => PseudoClass::FocusWithin,
							Some("first-child") => PseudoClass::FirstChild,
							Some("last-child") => PseudoClass::LastChild,
							Some("only-child") => PseudoClass::OnlyChild,
							Some("first-of-type") => PseudoClass::NthOfType(Nth::FIRST),
							Some("last-of-type") => PseudoClass::NthLastOfType(Nth::FIRST),
							Some("only-of-type") => PseudoClass::Is(CssList::Static(ONLY_OF_TYPE)),
							Some("root") => PseudoClass::Root,
							Some("scope") => PseudoClass::Scope,
							Some("host") => PseudoClass::Host,
							Some("empty") => PseudoClass::Empty,
							Some("checked") => PseudoClass::Checked,
							Some("disabled") => PseudoClass::Disabled,
							Some("-stencil-backdrop-dark") => PseudoClass::BackdropDark,
							Some("-stencil-backdrop-light") => PseudoClass::BackdropLight,
							Some("-stencil-backdrop-busy") => PseudoClass::BackdropBusy,
							_ => {
								return reject!(
									"error.unsupported_pseudo_class",
									lower = Text::Lowercase(name),
								);
							},
						});
					},
					Token::Function(name) => {
						let mut buf = [0u8; 64];
						let lower = crate::ascii_lower(&name, &mut buf);
						let inner = place.argument();
						let mut args = |place| {
							input
								.parse_nested_block(|i| arguments(i, place))
								.map(CssList::from)
						};
						let pseudo = match lower {
							Some("host") => {
								out.pseudo.push(PseudoClass::Host);
								PseudoClass::Is(args(inner)?)
							},
							Some("not") => PseudoClass::Not(args(inner)?),
							Some("is") => PseudoClass::Is(args(inner)?),
							Some("where") => PseudoClass::Where(args(inner)?),
							Some("has") if place.allows_has() => PseudoClass::Has(args(Place::Has)?),
							Some("has") => {
								return reject!("error.has_cannot_stand_inside_a_has_argument");
							},
							_ => input.parse_nested_block(|i| structural(&name, lower, i, inner))?,
						};
						out.pseudo.push(pseudo);
					},
					t => return unexpected(t),
				}
			},
			_ => {
				input.reset(&state);
				break;
			},
		}
		any = true;
	}
	if !any {
		let token = input.next()?.clone();
		return unexpected(token);
	}
	Ok((out, pseudo_element, None))
}

/// Parses the comma-separated complex selectors of `:not()`, `:is()` and
/// `:where()` (`place` [`Place::Plain`] or [`Place::InHas`]) or the relative
/// ones of `:has()` ([`Place::Has`]; the first combinator, a descendant step
/// unless written, links each to the anchor). No `&`, no pseudo-element.
fn arguments<'i>(input: &mut Parser<'i>, place: Place) -> ResultAt<'i, Vec<Selector>> {
	input.parse_comma_separated(|i| {
		let mut draft = draft(i, place)?;
		if draft.pseudo_element.is_some() {
			return reject!("error.pseudo_elements_are_not_allowed_in_a_selector");
		}
		let specificity = pack_specificity(draft.own_specificity());
		if let Some(link) = draft.leading {
			draft.parts[0].0 = link;
		}
		Ok(Selector { parts: draft.parts.into(), pseudo_element: None, specificity })
	})
}

/// Static lowering of `:only-of-type` (`:is(:first-of-type:last-of-type)`),
/// keeping specificity `(0, 1, 0)`.
const ONLY_OF_TYPE: &[Selector] = &[Selector {
	parts:          CssList::Static(&[(Combinator::Descendant, Compound {
		tag:     None,
		id:      None,
		classes: CssList::Static(&[]),
		attrs:   CssList::Static(&[]),
		pseudo:  CssList::Static(&[
			PseudoClass::NthOfType(Nth::FIRST),
			PseudoClass::NthLastOfType(Nth::FIRST),
		]),
	})]),
	pseudo_element: None,
	// Despite the two predicates, this is one pseudo-class: pack_specificity((0,
	// 1, 0)).
	specificity:    1 << 10,
}];

/// Parses a comma-separated compound list (`of S` arguments) standing at
/// `place`.
fn compound_list<'i>(input: &mut Parser<'i>, place: Place) -> ResultAt<'i, Vec<Compound>> {
	input.parse_comma_separated(|i| {
		i.skip_whitespace();
		let (c, pe, part) = compound(i, place, &mut false)?;
		if pe.is_some() || part.is_some() {
			return reject!("error.pseudo_elements_are_not_allowed_in_a_selector");
		}
		i.skip_whitespace();
		Ok(c)
	})
}

/// Parses the arguments of `:nth-child()` and friends, an `of S` list
/// standing at `place`. Any other name is reported as unsupported before its
/// arguments are read, which another grammar (`:host(.a)`) would fail as an
/// unexpected token.
fn structural<'i>(
	raw_name: &CowStr<'i>,
	lower: Option<&str>,
	input: &mut Parser<'i>,
	place: Place,
) -> ResultAt<'i, PseudoClass> {
	let nth = |i: &mut Parser<'i>| -> ResultAt<'i, Nth> {
		let (a, b) = parse_nth(i)?;
		Ok(Nth { a, b })
	};
	let of = |i: &mut Parser<'i>| -> ResultAt<'i, Option<CssList<Compound>>> {
		if i.try_parse(|i| i.expect_ident_matching("of")).is_ok() {
			return compound_list(i, place).map(|list| Some(list.into()));
		}
		Ok(None)
	};
	Ok(match lower {
		Some("nth-child") => {
			let n = nth(input)?;
			PseudoClass::NthChild(n, of(input)?)
		},
		Some("nth-last-child") => {
			let n = nth(input)?;
			PseudoClass::NthLastChild(n, of(input)?)
		},
		Some("nth-of-type") => PseudoClass::NthOfType(nth(input)?),
		Some("nth-last-of-type") => PseudoClass::NthLastOfType(nth(input)?),
		_ => {
			return reject!(
				"error.unsupported_pseudo_class_2",
				name = Text::Lowercase(raw_name.clone()),
			);
		},
	})
}

/// Parses the inside of `[...]`.
fn attribute<'i>(input: &mut Parser<'i>) -> ResultAt<'i, AttrSelector> {
	let name = input.expect_ident()?.to_ascii_lowercase().into();
	if input.is_exhausted() {
		return Ok(AttrSelector {
			name,
			op: AttrOp::Exists,
			value: CssText::default(),
			case_insensitive: false,
		});
	}
	let token = input.next()?.clone();
	let op = match token {
		Token::Delim('=') => AttrOp::Equals,
		Token::IncludeMatch => AttrOp::Includes,
		Token::DashMatch => AttrOp::DashMatch,
		Token::PrefixMatch => AttrOp::Prefix,
		Token::SuffixMatch => AttrOp::Suffix,
		Token::SubstringMatch => AttrOp::Substring,
		t => return unexpected(t),
	};
	let value = input.expect_ident_or_string()?.to_string().into();
	let case_insensitive = input.try_parse(|i| i.expect_ident_matching("i")).is_ok();
	if !case_insensitive {
		let _ = input.try_parse(|i| i.expect_ident_matching("s"));
	}
	Ok(AttrSelector { name, op, value, case_insensitive })
}
