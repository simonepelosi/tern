//! Storage for the CSS tree. Parsed nodes own their buffers; the macros use
//! the same types with references into the binary. Only writes to a static
//! buffer (for example during computed-value resolution) need a copy.

use std::{
	borrow::Borrow,
	cmp::Ordering,
	fmt,
	hash::{Hash, Hasher},
	iter::{Chain, Cloned},
	ops::{Deref, DerefMut},
	slice,
	sync::Arc,
	vec,
};

/// CSS text backed by a literal or a parser-owned string.
pub type CssText = Storage<str, String>;
/// Lists built incrementally by the CSS parser or embedded by a macro.
pub type CssList<T> = Storage<[T], Vec<T>>;
/// Immutable value lists shared by computed styles.
pub type CssShared<T> = Storage<[T], Arc<[T]>>;
/// Indirection for recursive or large nodes such as calc expressions.
pub type CssBox<T> = Storage<T, Box<T>>;

/// Static data and its owned counterpart compare and hash by contents.
pub enum Storage<B: ?Sized + 'static, O> {
	/// Data embedded directly in the executable.
	Static(&'static B),
	/// Data from parsing, interpolation or a mutation.
	Owned(O),
}

impl<B: ?Sized, O: Clone> Clone for Storage<B, O> {
	fn clone(&self) -> Self {
		match self {
			Self::Static(data) => Self::Static(data),
			Self::Owned(data) => Self::Owned(data.clone()),
		}
	}
}

impl<B: ?Sized, O: Deref<Target = B>> Deref for Storage<B, O> {
	type Target = B;

	fn deref(&self) -> &B {
		match self {
			Self::Static(data) => data,
			Self::Owned(data) => data,
		}
	}
}

impl<B: ?Sized, O: Deref<Target = B>> AsRef<B> for Storage<B, O> {
	fn as_ref(&self) -> &B {
		self
	}
}

impl<B: ?Sized, O: Deref<Target = B>> Borrow<B> for Storage<B, O> {
	fn borrow(&self) -> &B {
		self
	}
}

impl<B: ?Sized + fmt::Debug, O: Deref<Target = B>> fmt::Debug for Storage<B, O> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.deref().fmt(f)
	}
}

impl<B: ?Sized + fmt::Display, O: Deref<Target = B>> fmt::Display for Storage<B, O> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.deref().fmt(f)
	}
}

impl<B: ?Sized + Hash, O: Deref<Target = B>> Hash for Storage<B, O> {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.deref().hash(state);
	}
}

impl<B: ?Sized + PartialEq, O: Deref<Target = B>> PartialEq for Storage<B, O> {
	fn eq(&self, other: &Self) -> bool {
		**self == **other
	}
}
impl<B: ?Sized + Eq, O: Deref<Target = B>> Eq for Storage<B, O> {}
impl<B: ?Sized + PartialOrd, O: Deref<Target = B>> PartialOrd for Storage<B, O> {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		(**self).partial_cmp(other)
	}
}
impl<B: ?Sized + Ord, O: Deref<Target = B>> Ord for Storage<B, O> {
	fn cmp(&self, other: &Self) -> Ordering {
		(**self).cmp(other)
	}
}

impl CssText {
	/// Text independent of its backing store.
	pub const fn as_str(&self) -> &str {
		match self {
			Self::Static(s) => s,
			Self::Owned(s) => s.as_str(),
		}
	}

	/// Move out a parsed string, copying only an embedded literal.
	pub fn into_owned(self) -> String {
		match self {
			Self::Static(s) => s.to_owned(),
			Self::Owned(s) => s,
		}
	}
}
impl Default for CssText {
	fn default() -> Self {
		Self::Static("")
	}
}
impl From<String> for CssText {
	fn from(value: String) -> Self {
		Self::Owned(value)
	}
}
impl From<&str> for CssText {
	fn from(value: &str) -> Self {
		Self::Owned(value.into())
	}
}
impl From<CssText> for String {
	fn from(value: CssText) -> Self {
		value.into_owned()
	}
}
macro_rules! compare_text {
	($($ty:ty),+) => {$(
		impl PartialEq<$ty> for CssText {
			fn eq(&self, rhs: &$ty) -> bool { self.as_str() == AsRef::<str>::as_ref(rhs) }
		}
		impl PartialEq<CssText> for $ty {
			fn eq(&self, rhs: &CssText) -> bool { rhs == self }
		}
	)+};
}
compare_text!(str, &str, String);

impl<T> CssBox<T> {
	/// Owns a dynamically produced node.
	pub fn new(value: T) -> Self {
		Self::Owned(Box::new(value))
	}

	/// Moves out the owned node or clones the static node for editing.
	pub fn into_inner(self) -> T
	where
		T: Clone,
	{
		match self {
			Self::Static(value) => value.clone(),
			Self::Owned(value) => *value,
		}
	}
}
impl<T> From<Box<T>> for CssBox<T> {
	fn from(value: Box<T>) -> Self {
		Self::Owned(value)
	}
}
impl<T: Clone> DerefMut for CssBox<T> {
	fn deref_mut(&mut self) -> &mut T {
		if let Self::Static(value) = self {
			*self = Self::new((**value).clone());
		}
		let Self::Owned(value) = self else {
			unreachable!()
		};
		value
	}
}

impl<T> CssList<T> {
	/// Starts an empty parser buffer.
	pub const fn new() -> Self {
		Self::Owned(Vec::new())
	}

	/// The elements independent of storage.
	pub const fn as_slice(&self) -> &[T] {
		match self {
			Self::Static(items) => items,
			Self::Owned(items) => items.as_slice(),
		}
	}

	/// Whether the list is empty, including in const contexts.
	pub const fn is_empty(&self) -> bool {
		self.as_slice().is_empty()
	}

	/// Take the parser's allocation, copying only when the data is static.
	pub fn into_vec(self) -> Vec<T>
	where
		T: Clone,
	{
		match self {
			Self::Static(items) => items.to_vec(),
			Self::Owned(items) => items,
		}
	}
}
impl<T: Clone> CssList<T> {
	/// Mutable vector access for parser and editing operations.
	pub fn to_mut(&mut self) -> &mut Vec<T> {
		if let Self::Static(items) = self {
			*self = Self::Owned(items.to_vec());
		}
		let Self::Owned(items) = self else {
			unreachable!()
		};
		items
	}

	/// Appends a parsed item.
	pub fn push(&mut self, value: T) {
		self.to_mut().push(value);
	}

	/// Inserts a parsed item at a position in the list.
	pub fn insert(&mut self, index: usize, value: T) {
		self.to_mut().insert(index, value);
	}
}
impl<T: Clone> DerefMut for CssList<T> {
	fn deref_mut(&mut self) -> &mut [T] {
		self.to_mut()
	}
}
impl<T: Clone> Extend<T> for CssList<T> {
	fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
		self.to_mut().extend(iter);
	}
}
impl<T> From<Arc<[T]>> for CssShared<T> {
	fn from(items: Arc<[T]>) -> Self {
		Self::Owned(items)
	}
}
impl<T> CssShared<T> {
	/// Views the underlying slice.
	#[inline]
	#[must_use]
	pub fn as_slice(&self) -> &[T] {
		match self {
			Self::Static(items) => items,
			Self::Owned(items) => items,
		}
	}
}
impl<T: Clone> CssShared<T> {
	/// Hand the shared list to an API that requires a reference-counted buffer.
	pub fn into_arc(self) -> Arc<[T]> {
		match self {
			Self::Static(items) => Arc::from(items),
			Self::Owned(items) => items,
		}
	}
}
impl<T: Clone> DerefMut for CssShared<T> {
	fn deref_mut(&mut self) -> &mut [T] {
		if let Self::Static(items) = self {
			*self = Self::Owned(Arc::from(*items));
		}
		let Self::Owned(items) = self else {
			unreachable!()
		};
		Arc::make_mut(items)
	}
}

impl<T, O> Default for Storage<[T], O> {
	fn default() -> Self {
		Self::Static(&[])
	}
}
impl<T, O: From<Vec<T>>> From<Vec<T>> for Storage<[T], O> {
	fn from(items: Vec<T>) -> Self {
		Self::Owned(items.into())
	}
}
impl<T, O: From<[T; N]>, const N: usize> From<[T; N]> for Storage<[T], O> {
	fn from(items: [T; N]) -> Self {
		Self::Owned(items.into())
	}
}
impl<T, O: FromIterator<T>> FromIterator<T> for Storage<[T], O> {
	fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
		Self::Owned(iter.into_iter().collect())
	}
}
impl<'a, T, O: Deref<Target = [T]>> IntoIterator for &'a Storage<[T], O> {
	type IntoIter = std::slice::Iter<'a, T>;
	type Item = &'a T;

	fn into_iter(self) -> Self::IntoIter {
		self.iter()
	}
}
impl<'a, T: 'static, O> IntoIterator for &'a mut Storage<[T], O>
where
	Storage<[T], O>: DerefMut<Target = [T]>,
{
	type IntoIter = std::slice::IterMut<'a, T>;
	type Item = &'a mut T;

	fn into_iter(self) -> Self::IntoIter {
		self.iter_mut()
	}
}
impl<T: Clone> IntoIterator for CssList<T> {
	type IntoIter = Chain<vec::IntoIter<T>, Cloned<slice::Iter<'static, T>>>;
	type Item = T;

	fn into_iter(self) -> Self::IntoIter {
		// Move dynamic nodes out of their buffer. Static nodes hold only
		// references and scalar fields; never allocate a temporary vector.
		let (owned, borrowed) = match self {
			Self::Static(items) => (Vec::new(), items),
			Self::Owned(items) => (items, &[][..]),
		};
		owned.into_iter().chain(borrowed.iter().cloned())
	}
}
