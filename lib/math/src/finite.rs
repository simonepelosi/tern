//! Finite scalars for numeric ingress.

use std::fmt;

/// An `f32` that is neither NaN nor infinite: what a public numeric boundary
/// (an inline style number, an item extent estimate, a list stride) admits.
///
/// [`Self::new`] is the one rejection point: a non-finite input yields
/// `None` and the boundary taking it leaves its state as it was.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FiniteF32(f32);

impl FiniteF32 {
	/// Zero.
	pub const ZERO: Self = Self(0.0);

	/// `value` when finite.
	#[inline]
	#[must_use]
	pub const fn new(value: f32) -> Option<Self> {
		if value.is_finite() {
			Some(Self(value))
		} else {
			None
		}
	}

	/// The value.
	#[inline]
	#[must_use]
	pub const fn get(self) -> f32 {
		self.0
	}

	/// The value clamped to at least zero, still finite.
	#[inline]
	#[must_use]
	pub const fn non_negative(self) -> Self {
		Self(self.0.max(0.0))
	}
}

/// The non-finite input a [`FiniteF32`] boundary rejected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NotFinite(pub f32);

impl fmt::Display for NotFinite {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{} is not a finite number", self.0)
	}
}

impl std::error::Error for NotFinite {}

impl TryFrom<f32> for FiniteF32 {
	type Error = NotFinite;

	#[inline]
	fn try_from(value: f32) -> Result<Self, NotFinite> {
		Self::new(value).ok_or(NotFinite(value))
	}
}

impl From<FiniteF32> for f32 {
	#[inline]
	fn from(value: FiniteF32) -> Self {
		value.0
	}
}

impl Eq for FiniteF32 {}

impl Ord for FiniteF32 {
	#[inline]
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		self.0.partial_cmp(&other.0).expect("finite")
	}
}

impl PartialOrd for FiniteF32 {
	#[inline]
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl fmt::Display for FiniteF32 {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

#[cfg(test)]
mod tests {
	use super::{FiniteF32, NotFinite};

	#[test]
	fn signed_zeros_compare_equal() {
		let negative = FiniteF32::new(-0.0).unwrap();
		let positive = FiniteF32::ZERO;
		assert_eq!(negative, positive);
		assert_eq!(negative.cmp(&positive), std::cmp::Ordering::Equal);
		assert_eq!(negative.partial_cmp(&positive), Some(std::cmp::Ordering::Equal));
	}

	#[test]
	fn rejects_nan_and_infinities_and_keeps_zero_and_extremes() {
		assert_eq!(FiniteF32::new(f32::NAN), None);
		assert_eq!(FiniteF32::new(f32::INFINITY), None);
		assert_eq!(FiniteF32::new(f32::NEG_INFINITY), None);
		assert_eq!(FiniteF32::new(0.0).map(FiniteF32::get), Some(0.0));
		assert_eq!(FiniteF32::new(-0.0).map(FiniteF32::get), Some(-0.0));
		assert_eq!(FiniteF32::new(f32::MAX).map(FiniteF32::get), Some(f32::MAX));
		assert_eq!(FiniteF32::try_from(f32::NAN).map_err(|e| e.0.is_nan()), Err(true));
		assert_eq!(FiniteF32::try_from(f32::INFINITY), Err(NotFinite(f32::INFINITY)));
		assert_eq!(FiniteF32::new(-3.0).map(|v| v.non_negative().get()), Some(0.0));
	}
}
