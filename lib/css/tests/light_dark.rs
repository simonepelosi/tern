//! `light-dark()`: deferred like `var()`, picked per scheme at resolution, and
//! the selector arguments of `:where()`, `:is()`, `:not()` and `:has()`.
#![allow(clippy::literal_string_with_formatting_args, reason = "test CSS contains braces")]

use std::borrow::Cow;

use stencil_color::Rgba;
use stencil_css::{
	Combinator, DeclValue, Image, Property, PseudoClass, Scheme, Value, pack_specificity,
	parse_selectors, parse_stylesheet, pick_light_dark, resolve_unresolved,
};

/// Resolves `raw` for `property` under `scheme` with no custom properties.
fn resolve(property: Property, raw: &str, scheme: Scheme) -> Vec<(Property, Value)> {
	resolve_unresolved(property, raw, &|_| None, scheme).unwrap_or_else(|e| panic!("{raw}: {e}"))
}

/// The one color `raw` resolves to for `property` under `scheme`.
fn color(property: Property, raw: &str, scheme: Scheme) -> Rgba {
	match resolve(property, raw, scheme).as_slice() {
		[(_, Value::Color(c))] => *c,
		other => panic!("{raw}: expected one color, got {other:?}"),
	}
}

#[test]
fn picks_the_branch_for_the_scheme() {
	// A token's whole value: the branch is borrowed, no allocation per read.
	assert!(matches!(
		pick_light_dark("light-dark(#fff, #000)", Scheme::Light),
		Cow::Borrowed("#fff")
	));
	assert!(matches!(
		pick_light_dark(" light-dark(#fff,#000) ", Scheme::Dark),
		Cow::Borrowed("#000")
	));
	assert!(matches!(
		pick_light_dark("light-dark(light-dark(#1,#2), #3)", Scheme::Light),
		Cow::Borrowed("#1")
	));
	// Arguments may be any text (functions with commas inside), nested calls
	// resolve inside out, and the rest of the value is kept.
	let shadow = "0 0 0 1px light-dark(rgba(0,0,0,.1), light-dark(red, rgba(255,255,255,.2))), \
	              inset 0 1px 0 LIGHT-DARK( white , black )";
	assert_eq!(
		pick_light_dark(shadow, Scheme::Dark),
		"0 0 0 1px rgba(255,255,255,.2), inset 0 1px 0 black"
	);
	assert_eq!(
		pick_light_dark(shadow, Scheme::Light),
		"0 0 0 1px rgba(0,0,0,.1), inset 0 1px 0 white"
	);
	// Nothing to pick, inside strings included: the text itself.
	assert!(matches!(
		pick_light_dark("1px solid red", Scheme::Dark),
		Cow::Borrowed("1px solid red")
	));
	assert!(matches!(
		pick_light_dark("\"light-dark(a, b)\"", Scheme::Dark),
		Cow::Borrowed("\"light-dark(a, b)\"")
	));
	// Wrong arity stays as written, so the value fails to parse.
	assert!(matches!(
		pick_light_dark("light-dark(#fff)", Scheme::Dark),
		Cow::Borrowed("light-dark(#fff)")
	));
	assert!(matches!(
		pick_light_dark("light-dark(a, b, c)", Scheme::Light),
		Cow::Borrowed("light-dark(a, b, c)")
	));
	assert!(
		resolve_unresolved(Property::Color, "light-dark(#fff)", &|_| None, Scheme::Dark).is_err()
	);
}

#[test]
fn deep_light_dark_chains_borrow_the_selected_color() {
	let light = format!("{}red{}", "light-dark(".repeat(256), ", blue)".repeat(256));
	let dark = format!("{}blue{}", "light-dark(red, ".repeat(256), ")".repeat(256));
	let value = format!("  light-dark( {light}, {dark} )  ");
	assert!(matches!(pick_light_dark(&value, Scheme::Light), Cow::Borrowed("red")));
	assert!(matches!(pick_light_dark(&value, Scheme::Dark), Cow::Borrowed("blue")));
}

#[test]
fn deeply_nested_selected_branch_resolves_as_a_color() {
	let value = format!("{}red{}", "light-dark(".repeat(20_000), ",blue)".repeat(20_000));
	assert_eq!(color(Property::Color, &value, Scheme::Light), Rgba::new(1.0, 0.0, 0.0, 1.0));
}

#[test]
fn unquoted_url_delimiters_do_not_change_the_selected_image() {
	let value = "light-dark(none, url(/icon[.svg))";
	for (scheme, image) in
		[(Scheme::Light, Image::None), (Scheme::Dark, Image::Url("/icon[.svg".into()))]
	{
		assert_eq!(resolve(Property::BackgroundImage, value, scheme), [(
			Property::BackgroundImage,
			Value::Images([image].into())
		)]);
	}
}

#[test]
fn escaped_delimiters_are_part_of_their_identifier() {
	for (value, light, dark) in [
		(r"light-dark(Geist, Dark\[)", "Geist", r"Dark\["),
		(r"light-dark(a\,b\), c\(\')", r"a\,b\)", r"c\(\'"),
		(r"light-dark(a\é, b)", r"a\é", "b"),
	] {
		assert_eq!(pick_light_dark(value, Scheme::Light), light);
		assert_eq!(pick_light_dark(value, Scheme::Dark), dark);
	}
}

#[test]
fn wide_discarded_branches_need_no_allocation() {
	let gradient = format!("linear-gradient({}red)", "light-dark(red, blue), ".repeat(128));
	for (scheme, value) in [
		(Scheme::Light, format!("light-dark(none, {gradient})")),
		(Scheme::Dark, format!("light-dark({gradient}, none)")),
	] {
		let allocations = crate::counted(|| {
			assert!(matches!(pick_light_dark(&value, scheme), Cow::Borrowed("none")));
		});
		assert_eq!(allocations, 0);
	}
}

#[test]
fn nested_picks_respect_branch_boundaries_and_malformed_calls() {
	let value = concat!(
		"light-dark(light-dark(a, b), rgb(1, light-dark(2, 3), 4)) ",
		r#"light-dark("x,)", [y,z] /*,)*/)"#
	);
	assert_eq!(pick_light_dark(value, Scheme::Light), r#"a "x,)""#);
	assert_eq!(pick_light_dark(value, Scheme::Dark), "rgb(1, 3, 4) [y,z] /*,)*/");

	let malformed = "light-dark(light-dark(a,b), c, d) light-dark(e, light-dark(f,g)";
	assert_eq!(
		pick_light_dark(malformed, Scheme::Dark),
		"light-dark(b, c, d) light-dark(e, light-dark(f,g)"
	);
}

#[test]
fn declarations_with_light_dark_defer_to_the_cascade() {
	let (sheet, errors) = parse_stylesheet(
		".a{color:light-dark(#111,#eee);border:1px solid light-dark(red,blue);opacity:1}",
		"t.css",
	);
	assert!(errors.is_empty(), "{errors:?}");
	let [rule] = sheet.rules.as_slice() else {
		panic!("{:#?}", sheet.rules)
	};
	let deferred: Vec<_> = rule
		.declarations
		.iter()
		.filter(|d| matches!(d.value, DeclValue::Unresolved(_)))
		.map(|d| d.property)
		.collect();
	assert_eq!(deferred, [Property::Color, Property::Border]);
	assert!(matches!(rule.declarations[2].value, DeclValue::Value(Value::Number(_))));
	// Resolution picks per scheme and still expands the shorthand.
	let dark = resolve(Property::Border, "1px solid light-dark(red,blue)", Scheme::Dark);
	assert!(dark.contains(&(Property::BorderTopColor, Value::Color(Rgba::new(0.0, 0.0, 1.0, 1.0)))));
	assert_eq!(
		color(Property::Color, "light-dark(#111,#eee)", Scheme::Light),
		Rgba::new(17.0 / 255.0, 17.0 / 255.0, 17.0 / 255.0, 1.0)
	);
	// Through a custom property: the branch is picked where the var is used.
	let vars = |name: &str| (name == "--paint").then(|| "light-dark(#111, #eee)".to_owned());
	let via_var = resolve_unresolved(Property::Color, "var(--paint)", &vars, Scheme::Dark).unwrap();
	assert_eq!(via_var, [(
		Property::Color,
		Value::Color(Rgba::new(238.0 / 255.0, 238.0 / 255.0, 238.0 / 255.0, 1.0))
	)]);
}

#[test]
fn scheme_follows_the_computed_color_scheme() {
	let of = |src: &str| {
		let (sheet, _) = parse_stylesheet(&format!(":root{{color-scheme:{src}}}"), "t.css");
		match &sheet.rules[0].declarations[0].value {
			DeclValue::Value(v) => Scheme::of(v),
			other => panic!("{other:?}"),
		}
	};
	assert_eq!(of("dark"), Scheme::Dark);
	assert_eq!(of("light"), Scheme::Light);
	assert_eq!(of("normal"), Scheme::Light);
	assert_eq!(of("light dark"), Scheme::Light);
}

#[test]
fn where_adds_no_specificity() {
	let specificity = |src: &str| parse_selectors(src).unwrap()[0].specificity;
	assert_eq!(specificity(":where(.a,#b) .c"), pack_specificity((0, 1, 0)));
	assert_eq!(specificity(":is(.a,#b) .c"), pack_specificity((1, 1, 0)));
	assert_eq!(specificity("button:where(.btn:hover)"), pack_specificity((0, 0, 1)));
	// Nested compounds still parse; a pseudo-element inside is rejected.
	assert!(parse_selectors(":where(.a::before)").is_err());
}

#[test]
fn is_where_and_not_take_complex_selectors() {
	let specificity = |src: &str| parse_selectors(src).unwrap()[0].specificity;
	// The most specific argument, each counted whole (combinators included).
	assert_eq!(specificity(":is(.a .b, #c) td"), pack_specificity((1, 0, 1)));
	assert_eq!(specificity(":is(.a > .b + .c)"), pack_specificity((0, 3, 0)));
	assert_eq!(specificity(":not(table.x th)"), pack_specificity((0, 1, 2)));
	assert_eq!(specificity(":where(table.x th, .a .b .c)"), pack_specificity((0, 0, 0)));
	// Round trip through the serializer.
	for src in [":where(table.x th)", ":is(.a > .b, .c + .d)", ":not(.off *)", ".a ~ .b:has(~ .c)"] {
		assert_eq!(parse_selectors(src).unwrap()[0].to_string(), src);
	}
	// What an argument may not hold.
	for bad in [":is(> .a)", ":where(.a ::before)", ":not(.a,)", ":is(& .a)"] {
		assert!(parse_selectors(bad).is_err(), "{bad}");
	}
}

#[test]
fn has_takes_relative_selectors() {
	let first = |src: &str| {
		parse_selectors(src)
			.unwrap_or_else(|e| panic!("{src}: {e}"))
			.remove(0)
	};
	// Like `:is()`: the most specific argument.
	assert_eq!(first(".a:has(> #b, .c .d)").specificity, pack_specificity((1, 1, 0)));
	assert_eq!(first(":has(+ li.x)").specificity, pack_specificity((0, 1, 1)));
	// Each argument's first combinator links it to the anchor.
	let PseudoClass::Has(args) = &first(":has(img, > .a, + .b .c, ~ .d)").parts[0].1.pseudo[0]
	else {
		panic!("has")
	};
	let links: Vec<_> = args.iter().map(|s| s.parts[0].0).collect();
	assert_eq!(links, [
		Combinator::Descendant,
		Combinator::Child,
		Combinator::NextSibling,
		Combinator::SubsequentSibling
	]);
	assert_eq!(args[2].parts[1].0, Combinator::Descendant);
	// No `:has()` within a `:has()`, however deep; no pseudo-element, no
	// empty argument.
	for bad in [
		":has(:has(.a))",
		":has(:not(:is(:has(.a))))",
		":has(:nth-child(1 of :has(.a)))",
		":has(.a::before)",
		":has()",
		":has(.a,)",
		":has(.a >)",
	] {
		assert!(parse_selectors(bad).is_err(), "{bad}");
	}
	assert!(parse_selectors(":is(:has(.a)) :not(:has(+ .b))").is_ok());
}
