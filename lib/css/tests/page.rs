//! Parses the page's entire stylesheet and checks what the UI relies on.

use std::collections::HashMap;

use stencil_css::{
	BgSize, DeclValue, Declaration, FilterFn, Length, MediaEnv, MediaQuery, Property, PseudoClass,
	Scheme, StyleRule, Stylesheet, TimingFunction, TransitionTarget, Value, for_each_var,
	interpolate, pack_specificity, parse_selectors, parse_stylesheet, parse_value,
	resolve_unresolved, substitute_vars,
};

/// The page's stylesheet, verbatim.
const PAGE: &str = include_str!("fixtures/page.css");

/// Parses the fixture, failing on any error.
fn sheet() -> Stylesheet {
	let (sheet, errors) = parse_stylesheet(PAGE, "page.css");
	let report: Vec<String> = errors.iter().map(ToString::to_string).collect();
	assert!(report.is_empty(), "{} parse errors:\n{}", report.len(), report.join("\n"));
	sheet
}

/// Whether the rule's selector is exactly `.class`.
fn is_class_rule(rule: &StyleRule, class: &str) -> bool {
	let [selector] = rule.selectors.as_slice() else {
		return false;
	};
	let [(_, compound)] = selector.parts.as_slice() else {
		return false;
	};
	selector.pseudo_element.is_none()
		&& rule.media.is_none()
		&& compound.tag.is_none()
		&& compound.pseudo.is_empty()
		&& compound.attrs.is_empty()
		&& compound.classes.as_slice() == [class]
}

/// The unique `.class` rule.
fn class_rule<'a>(sheet: &'a Stylesheet, class: &str) -> &'a StyleRule {
	let mut matches = sheet.rules.iter().filter(|r| is_class_rule(r, class));
	let rule = matches.next().unwrap_or_else(|| panic!("no .{class} rule"));
	assert!(matches.next().is_none(), "several .{class} rules");
	rule
}

/// The last declaration of `property` in `rule`.
fn decl(rule: &StyleRule, property: Property) -> &Declaration {
	rule
		.declarations
		.iter()
		.rev()
		.find(|d| d.property == property)
		.unwrap_or_else(|| panic!("no {property:?}"))
}

/// The typed value of `property` in `rule`.
fn typed(rule: &StyleRule, property: Property) -> &Value {
	match &decl(rule, property).value {
		DeclValue::Value(v) => v,
		other => panic!("{property:?} is not typed: {other:?}"),
	}
}

/// Custom properties from `:root` (and `[data-theme=dark]` when `dark`), later
/// rules winning.
fn tokens(sheet: &Stylesheet, dark: bool) -> HashMap<String, String> {
	let mut map = HashMap::new();
	for rule in sheet.rules.iter().filter(|r| r.media.is_none()) {
		let [selector] = rule.selectors.as_slice() else {
			continue;
		};
		let [(_, compound)] = selector.parts.as_slice() else {
			continue;
		};
		let is_root = compound.pseudo.as_slice() == [PseudoClass::Root]
			&& compound.attrs.is_empty()
			&& compound.classes.is_empty();
		let is_dark = compound.pseudo.is_empty()
			&& compound.classes.is_empty()
			&& compound.tag.is_none()
			&& compound.attrs.len() == 1
			&& compound.attrs[0].name == "data-theme"
			&& compound.attrs[0].value == "dark";
		if is_root || (dark && is_dark) {
			for d in &rule.declarations {
				if let DeclValue::Custom { name, value } = &d.value {
					map.insert(name.as_str().to_owned(), value.as_str().to_owned());
				}
			}
		}
	}
	map
}

#[test]
fn page_parses_without_errors() {
	let sheet = sheet();
	assert_eq!(sheet.keyframes.len(), 28);
	assert!(sheet.keyframes_named("segIn").is_some());
	assert!(sheet.keyframes_named("toastIn").is_some());
	let beat = sheet.keyframes_named("beat").expect("beat");
	let offsets = &beat.frames[1].offsets;
	assert_eq!(offsets.len(), 2);
	assert!((offsets[0] - 0.7).abs() < 1e-6 && (offsets[1] - 1.0).abs() < 1e-6);
	assert_eq!(sheet.font_faces.len(), 4);
	assert_eq!(sheet.font_faces[0].weight, (100.0, 900.0));
	assert_eq!(sheet.font_faces[3].weight, (400.0, 400.0));
	// `:root{` is on line 7 of the fixture.
	assert_eq!(sheet.rules[0].line, 7);
}

#[test]
fn media_queries() {
	let sheet = sheet();
	let media: Vec<MediaQuery> = sheet.rules.iter().filter_map(|r| r.media).collect();
	assert_eq!(media.len(), 4);
	let narrow: Vec<&MediaQuery> = media
		.iter()
		.filter(|m| m.max_width == Some(1360.0))
		.collect();
	assert_eq!(narrow.len(), 2);
	assert_eq!(media.iter().filter(|m| m.max_height == Some(860.0)).count(), 1);
	assert_eq!(media.iter().filter(|m| m.reduced_motion).count(), 1);
	let at = |width| MediaEnv { width, height: 900.0, ..MediaEnv::default() };
	assert!(narrow[0].matches(&at(1360.0)));
	assert!(!narrow[0].matches(&at(1440.0)));
}

#[test]
fn nav_row_expands_shorthands() {
	let sheet = sheet();
	let rule = class_rule(&sheet, "nav-row");
	assert_eq!(rule.declarations.len(), 25);
	assert_eq!(typed(rule, Property::Height), &Value::Length(Length::Px(32.0)));
	for corner in Property::BorderRadius.longhands() {
		assert_eq!(typed(rule, *corner), &Value::Radius(Length::Px(8.0), Length::Px(8.0)));
	}
	assert_eq!(typed(rule, Property::PaddingLeft), &Value::Length(Length::Px(10.0)));
	assert_eq!(typed(rule, Property::FlexShrink), &Value::Number(0.0));
	assert_eq!(
		typed(rule, Property::TransitionProperty),
		&Value::TransitionProperties(
			[
				TransitionTarget::Property(Property::Background),
				TransitionTarget::Property(Property::Color),
				TransitionTarget::Property(Property::Transform),
			]
			.into()
		)
	);
	let Value::Times(durations) = typed(rule, Property::TransitionDuration) else {
		panic!("durations")
	};
	assert_eq!(durations.len(), 3);
	assert!((durations[2] - 0.1).abs() < 1e-6);
	assert!(matches!(decl(rule, Property::Color).value, DeclValue::Unresolved(_)));
}

#[test]
fn background_layer_position_and_size() {
	let sheet = sheet();
	let rule = class_rule(&sheet, "field");
	let size = Some(Length::Px(16.0));
	assert_eq!(
		typed(rule, Property::BackgroundSize),
		&Value::Sizes([BgSize::Explicit(size.clone(), size)].into())
	);
	let Value::Positions(positions) = typed(rule, Property::BackgroundPosition) else {
		panic!("positions")
	};
	assert_eq!(positions.len(), 1);
	assert!(positions[0].x.is_zero() && positions[0].y.is_zero());
}

#[test]
fn sheet_shadow_resolves_to_five_shadows() {
	let sheet = sheet();
	let rule = class_rule(&sheet, "sheet");
	let DeclValue::Unresolved(raw) = &decl(rule, Property::BoxShadow).value else {
		panic!("box-shadow should stay unresolved");
	};
	assert_eq!(raw, "var(--sheet-in),var(--sheet-drop)");
	let light = tokens(&sheet, false);
	let substituted =
		substitute_vars(raw, &|name: &str| light.get(name).cloned()).expect("tokens resolve");
	let Value::Shadows(shadows) =
		parse_value(Property::BoxShadow, &substituted).expect("valid shadows")
	else {
		panic!("not shadows");
	};
	assert_eq!(shadows.len(), 5);
	assert!(shadows[0].inset && shadows[1].inset && !shadows[2].inset);
	assert_eq!(shadows[3].blur, Length::Px(60.0));
	assert_eq!(shadows[3].spread, Length::Px(-26.0));
}

#[test]
fn every_var_declaration_resolves_in_both_themes() {
	let sheet = sheet();
	for dark in [false, true] {
		let tokens = tokens(&sheet, dark);
		let lookup = |name: &str| tokens.get(name).cloned();
		let scheme = if dark { Scheme::Dark } else { Scheme::Light };
		let rule_decls = sheet.rules.iter().flat_map(|r| &r.declarations);
		let frame_decls = sheet
			.keyframes
			.iter()
			.flat_map(|k| &k.frames)
			.flat_map(|f| &f.declarations);
		let mut failures = Vec::new();
		let mut resolved = 0;
		for d in rule_decls.chain(frame_decls) {
			if let DeclValue::Unresolved(raw) = &d.value {
				match resolve_unresolved(d.property, raw, &lookup, scheme) {
					Ok(_) => resolved += 1,
					Err(e) => failures.push(format!("{}: {raw}: {e}", d.property.name())),
				}
			}
		}
		assert!(failures.is_empty(), "dark={dark}:\n{}", failures.join("\n"));
		assert!(resolved > 400, "only {resolved} var() declarations");
	}
}

#[test]
fn missing_var_without_fallback_is_unresolvable() {
	let lookup = |name: &str| (name == "--a").then(|| "1px".to_owned());
	assert_eq!(
		substitute_vars("calc(var(--a) + var(--b, var(--a)))", &lookup).as_deref(),
		Some("calc(1px + 1px)")
	);
	assert_eq!(substitute_vars("var(--b)", &lookup), None);
	assert_eq!(substitute_vars("var(--mx,30%) -10%", &lookup).as_deref(), Some("30% -10%"));
}

#[test]
fn a_value_that_cannot_be_substituted_leaves_the_fallback() {
	let lookup = |name: &str| match name {
		"--a" => Some("1px var(--missing)"),
		"--b" => Some("var(--a) 2px"),
		"--loop" => Some("var(--loop, 3px)"),
		_ => None,
	};
	assert_eq!(substitute_vars("0 var(--a, 4px) 5px", &lookup).as_deref(), Some("0 4px 5px"));
	assert_eq!(substitute_vars("var(--b, var(--a, 6px))", &lookup).as_deref(), Some("6px"));
	assert_eq!(substitute_vars("var(--b)", &lookup), None);
	assert_eq!(substitute_vars("var(--loop, 7px)", &lookup), None);
}

#[test]
fn values_doubling_at_every_step_stop_at_a_limit() {
	for text in ["x", ""] {
		let lookup = |name: &str| {
			let level: u32 = name.strip_prefix("--v")?.parse().ok()?;
			Some(match level.checked_sub(1) {
				Some(below) => format!("var(--v{below})var(--v{below})"),
				None => text.to_owned(),
			})
		};
		assert_eq!(substitute_vars("var(--v4)", &lookup), Some(text.repeat(16)));
		assert!(substitute_vars("var(--v22)", &lookup).is_none(), "{text:?}");
	}
}

#[test]
fn var_references_include_fallbacks_but_not_strings() {
	let mut names = Vec::new();
	for_each_var(
		"calc(var( --a) + var(--b-c, var(--d))) \"var(--e)\" /* var(--f) */ novar(--g) VAR(--h)",
		|name| names.push(name.to_owned()),
	);
	assert_eq!(names, ["--a", "--b-c", "--d", "--h"]);
	// Escapes belong to the name, as in `substitute_vars`.
	names.clear();
	for_each_var(r"var(--a\62,var( --c\2e d ))var(--e", |name| names.push(name.to_owned()));
	assert_eq!(names, [r"--a\62", r"--c\2e d", "--e"]);
}

#[test]
fn out_easing_is_monotonic_from_zero_to_one() {
	let Value::Timings(timings) =
		parse_value(Property::TransitionTimingFunction, "cubic-bezier(.16,1,.3,1)").unwrap()
	else {
		panic!("not a timing list");
	};
	let out = timings[0];
	assert!(out.evaluate(0.0).abs() < 1e-6);
	assert!((out.evaluate(1.0) - 1.0).abs() < 1e-6);
	let mut previous = 0.0;
	for step in 1..=200_u8 {
		let y = out.evaluate(f32::from(step) / 200.0);
		assert!(y + 1e-6 >= previous, "not monotonic at step {step}");
		previous = y;
	}
	// Chrome's `ease` at 50% progress.
	assert!((TimingFunction::EASE.evaluate(0.5) - 0.802_403_4).abs() < 1e-4);
}

#[test]
fn blur_interpolates_from_keyframes() {
	let sheet = sheet();
	let tk = sheet.keyframes_named("tk").expect("tk");
	let filter = |i: usize| {
		let d = tk.frames[i]
			.declarations
			.iter()
			.find(|d| d.property == Property::Filter)
			.expect("filter");
		match &d.value {
			DeclValue::Value(v) => v.clone(),
			other => panic!("untyped filter {other:?}"),
		}
	};
	let mid = interpolate(&filter(0), &filter(1), 0.5);
	assert_eq!(mid, Some(Value::Filters([FilterFn::Blur(Length::Px(2.0))].into())));
}

#[test]
fn specificity_follows_selectors_4() {
	let specificity = |src: &str| parse_selectors(src).expect(src)[0].specificity;
	assert_eq!(specificity("#a#a"), pack_specificity((2, 0, 0)));
	assert_eq!(specificity("#a#b"), pack_specificity((2, 0, 0)));
	assert_eq!(specificity("#crumbs button.seg:hover"), pack_specificity((1, 2, 1)));
	assert_eq!(specificity(":root:not([data-theme=dark]) .md"), pack_specificity((0, 3, 0)));
	assert_eq!(specificity("*::before"), pack_specificity((0, 0, 1)));
	assert_eq!(
		specificity(".rv-plan li:not([data-step=\"1\"]):not([data-step=\"2.1\"]) .port"),
		pack_specificity((0, 4, 1))
	);
}

#[test]
fn every_initial_value_parses() {
	for property in Property::BUILTIN_LONGHANDS {
		assert!(property.initial().is_some(), "initial value of {} does not parse", property.name());
	}
}

#[test]
fn clip_path_inset_round_parses_and_interpolates() {
	use stencil_css::{ClipShape, InsetRect};
	let inset = |value: &Value| -> InsetRect {
		let Value::ClipPath(clip) = value else {
			panic!("not a clip")
		};
		let Some(ClipShape::Inset(rect)) = &clip.shape else {
			panic!("not an inset")
		};
		rect.clone()
	};
	let open = parse_value(Property::ClipPath, "inset(0px 12px round 29px)").unwrap();
	let rect = inset(&open);
	assert_eq!(rect.left, Length::Px(12.0));
	assert_eq!(rect.bottom, Length::Px(0.0));
	assert!(
		rect
			.radii
			.iter()
			.all(|r| *r == (Length::Px(29.0), Length::Px(29.0)))
	);

	let elliptical =
		inset(&parse_value(Property::ClipPath, "inset(10% round 4px 8px / 50%)").unwrap());
	assert_eq!(elliptical.radii[0], (Length::Px(4.0), Length::Percent(50.0)));
	assert_eq!(elliptical.radii[3], (Length::Px(8.0), Length::Percent(50.0)));
	assert!(parse_value(Property::ClipPath, "inset(0 round -1px)").is_err());

	let closed = parse_value(Property::ClipPath, "inset(0px 40px)").unwrap();
	let mid = inset(&interpolate(&open, &closed, 0.5).expect("interpolable insets"));
	assert_eq!(mid.right, Length::Px(26.0));
	assert_eq!(mid.radii[2], (Length::Px(14.5), Length::Px(14.5)));
}

#[test]
fn clip_shapes_preserve_boxes_fill_rules_and_positions() {
	let parse = |s: &str| parse_value(Property::ClipPath, s);
	for input in [
		"padding-box circle(40% at right 10px bottom 20%)",
		"ellipse(farthest-side closest-side at top left)",
		"circle(closest-side at center bottom 4px)",
		"polygon(evenodd, 0 0, 100% 0, 80% 100%) content-box",
		"path(evenodd, 'M0 0 L40 0 L20 40z')",
		"margin-box",
	] {
		let value = parse(input).unwrap();
		assert_eq!(parse(&value.to_string()).unwrap(), value, "{input}");
	}
	for invalid in ["ellipse(10px)", "circle(-2px)", "polygon(evenodd 0 0)", "path('M0 0 L')"] {
		assert!(parse(invalid).is_err(), "{invalid}");
	}
}

#[test]
fn structural_pseudo_classes_parse_with_specificity() {
	use stencil_css::Nth;
	let first = |src: &str| parse_selectors(src).expect(src).remove(0);
	let s = first("li:nth-child(2n+1 of .on, .hot)");
	let [(_, compound)] = s.parts.as_slice() else {
		panic!("one compound")
	};
	let PseudoClass::NthChild(nth, Some(of)) = &compound.pseudo[0] else {
		panic!("nth-child")
	};
	assert_eq!(*nth, Nth { a: 2, b: 1 });
	assert_eq!(of.len(), 2);
	// The pseudo-class plus its most specific `of` argument.
	assert_eq!(s.specificity, pack_specificity((0, 2, 1)));
	assert_eq!(first(":nth-last-of-type(-n+3)").specificity, pack_specificity((0, 1, 0)));
	let pseudo = |src: &str| first(src).parts[0].1.pseudo[0].clone();
	assert_eq!(pseudo(":first-of-type"), PseudoClass::NthOfType(Nth::FIRST));
	assert_eq!(pseudo(":last-of-type"), PseudoClass::NthLastOfType(Nth::FIRST));
	assert_eq!(pseudo(":only-child"), PseudoClass::OnlyChild);
	assert_eq!(pseudo(":nth-child(odd)"), PseudoClass::NthChild(Nth { a: 2, b: 1 }, None));
	assert!(parse_selectors(":nth-child(2x)").is_err());
	// `:host(.b)` is the host test plus its compound argument, counted as
	// a pseudo-class plus that argument.
	let host = first(".a:host(.b)");
	let [(_, compound)] = host.parts.as_slice() else {
		panic!("one compound")
	};
	assert_eq!(compound.pseudo[0], PseudoClass::Host);
	assert!(matches!(&compound.pseudo[1], PseudoClass::Is(args) if args.len() == 1));
	assert_eq!(host.specificity, pack_specificity((0, 3, 0)));

	let even = Nth { a: 2, b: 0 };
	assert!(even.matches(2) && even.matches(4) && !even.matches(1) && !even.matches(3));
	let first_three = Nth { a: -1, b: 3 };
	assert!(first_three.matches(1) && first_three.matches(3) && !first_three.matches(4));
}

#[test]
fn individual_transform_properties_parse_and_interpolate() {
	use stencil_css::Transform;
	let one = |p: Property, src: &str| match parse_value(p, src).expect(src) {
		Value::Transforms(list) => list,
		other => panic!("{src}: {other:?}"),
	};
	assert_eq!(one(Property::Scale, ".25"), Transform::scale(0.25));
	assert_eq!(one(Property::Scale, "50% 2 3"), Transform::scale3d(0.5, 2.0, 3.0));
	assert_eq!(one(Property::Translate, "0"), Transform::translate(0.0, 0.0));
	assert_eq!(
		one(Property::Translate, "-7px 10% 2px"),
		Transform::translate3d(-7.0, Length::Percent(10.0), 2.0)
	);
	assert!(parse_value(Property::Translate, "1px 2px 3%").is_err());
	assert_eq!(one(Property::Rotate, "45deg"), Transform::rotate(45.0));
	assert_eq!(one(Property::Rotate, "y 90deg"), Transform::rotate_y(90.0));
	assert_eq!(one(Property::Rotate, "1 0 0 .5turn"), Transform::rotate_x(180.0));
	assert!(Property::Scale.animatable());
	assert!(matches!(Property::Scale.initial(), Some(Value::Transforms(list)) if list.is_empty()));

	// `none` interpolates as the identity; components interpolate one by one.
	let none = parse_value(Property::Scale, "none").unwrap();
	let quarter = parse_value(Property::Scale, ".25").unwrap();
	assert_eq!(interpolate(&none, &quarter, 0.5), Some(Value::from(Transform::scale(0.625))));
	let shake = interpolate(
		&parse_value(Property::Translate, "-7px").unwrap(),
		&parse_value(Property::Translate, "6px").unwrap(),
		0.5,
	);
	assert_eq!(shake, Some(Value::from(Transform::translate_x(-0.5))));
}
