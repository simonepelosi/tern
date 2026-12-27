//! Vendor longhands kept in core (`-stencil-caret-animation`) and the finite
//! length grammar registered properties and functions build on
//! ([`crate::grammar`]). Clocks are seconds; geometry uses length-percentages
//! (including `calc()`).

use cssparser::Parser;

use crate::{
	Length, Property, Value,
	diagnostic::{ResultAt, reject},
	values,
};

/// Parses finite seconds, optionally strictly positive.
pub fn time<'i>(input: &mut Parser<'i>, positive: bool) -> ResultAt<'i, f32> {
	let value = values::time(input)?;
	if !value.is_finite() || value < 0.0 || (positive && value == 0.0) {
		return reject!("error.time_must_be_finite_and_nonnegative_positive_where");
	}
	Ok(value)
}
fn finite_calc(calc: &crate::Calc) -> bool {
	use crate::Calc as C;
	match calc {
		C::Leaf(l) => finite_length(l),
		C::Number(n) => n.is_finite(),
		C::Sum(a, b) | C::Difference(a, b) | C::Product(a, b) => finite_calc(a) && finite_calc(b),
		C::Quotient(a, b) => {
			finite_calc(a) && finite_calc(b) && !matches!(b.as_ref(), C::Number(n) if *n == 0.0)
		},
		C::Min(v) | C::Max(v) => !v.is_empty() && v.iter().all(finite_calc),
	}
}
fn finite_length(length: &Length) -> bool {
	match length {
		Length::Calc(c) => finite_calc(c),
		_ => length.split().is_some_and(|(_, v)| v.is_finite()),
	}
}
/// Whether a calculation has length dimensionality; invalid products and sums
/// fail.
fn calc_dimension(calc: &crate::Calc) -> Option<bool> {
	use crate::Calc as C;
	match calc {
		C::Leaf(_) => Some(true),
		C::Number(_) => Some(false),
		C::Sum(a, b) | C::Difference(a, b) => {
			let a = calc_dimension(a)?;
			let b = calc_dimension(b)?;
			(a == b).then_some(a)
		},
		C::Product(a, b) => {
			let a = calc_dimension(a)?;
			let b = calc_dimension(b)?;
			(!(a && b)).then_some(a || b)
		},
		C::Quotient(a, b) => {
			let a = calc_dimension(a)?;
			let b = calc_dimension(b)?;
			(!b).then_some(a)
		},
		C::Min(items) | C::Max(items) => {
			let first = calc_dimension(items.first()?)?;
			items
				.iter()
				.all(|c| calc_dimension(c) == Some(first))
				.then_some(first)
		},
	}
}
/// Parses a finite `<length-percentage>` (`calc()`, `min()`, `max()` and
/// `clamp()` of length dimension included).
pub fn length<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Length> {
	let state = input.state();
	let token = input.next()?.clone();
	let length = if let cssparser::Token::Function(name) = token {
		if !values::is_math_fn(&name) {
			return reject!("error.expected_a_length_calculation");
		}
		let calc = input.parse_nested_block(|i| values::math_fn_token(name, i))?;
		if calc_dimension(&calc) != Some(true) || !finite_calc(&calc) {
			return reject!("error.invalid_dimensions_or_nonfinite_length_calculation");
		}
		Length::from_calc(calc)
	} else {
		input.reset(&state);
		values::length(input, false)?
	};
	if !finite_length(&length) {
		return reject!("error.length_must_be_finite");
	}
	Ok(length)
}
/// Parses a finite `<length-percentage>` that is not negative (a
/// calculation's sign shows only once it resolves).
pub fn nonnegative_length<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Length> {
	positive_length(input, false)
}
fn positive_length<'i>(input: &mut Parser<'i>, strict: bool) -> ResultAt<'i, Length> {
	let length = length(input)?;
	if length
		.split()
		.is_some_and(|(_, n)| n < 0.0 || (strict && n == 0.0))
	{
		return reject!("error.length_must_be_nonnegative_positive_where_required");
	}
	Ok(length)
}
/// Parses native extension longhands.
pub fn property<'i>(property: Property, input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	use Property as P;
	Ok(match property {
		P::StencilCaretAnimation => {
			Value::CaretAnimation(if let Ok(name) = input.try_parse(|i| i.expect_ident_cloned()) {
				let mut buf = [0u8; 64];
				match crate::ascii_lower(&name, &mut buf) {
					Some("auto") => None,
					Some("blink") => Some([0.5, 0.5, 0.0]),
					Some("breathe") => Some([0.68, 0.32, 0.07]),
					Some("steady") => Some([0.5, 0.0, 0.0]),
					_ => return reject!("error.unknown_caret_animation"),
				}
			} else {
				input.expect_function_matching("caret")?;
				Some(input.parse_nested_block(|i| {
					let on = time(i, true)?;
					i.expect_comma()?;
					let off = time(i, false)?;
					i.expect_comma()?;
					Ok([on, off, time(i, false)?])
				})?)
			})
		},
		_ => return reject!("error.not_a_native_effect_property"),
	})
}
