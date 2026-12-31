//! CSS Nesting: what nested rules flatten to, where they sit in the sheet's
//! order, and what they are rejected for.
#![allow(clippy::literal_string_with_formatting_args, reason = "test CSS contains braces")]

use stencil_css::{
	MediaEnv, MediaQuery, ParseError, Property, Scheme, StyleRule, Stylesheet, pack_specificity,
	parse_selectors, parse_stylesheet,
};

/// Parses `src`, failing on any error.
fn parse(src: &str) -> Stylesheet {
	let (sheet, errors) = parse_stylesheet(src, "t.css");
	assert!(errors.is_empty(), "{errors:?}");
	sheet
}

/// Parses `src`, returning only its errors.
fn errors(src: &str) -> Vec<ParseError> {
	parse_stylesheet(src, "t.css").1
}

/// The rule's selectors as the flat selectors they equal, with their
/// specificities.
fn flat(rule: &StyleRule) -> Vec<(stencil_css::Selector, u32)> {
	rule
		.selectors
		.iter()
		.map(|s| (s.clone(), s.specificity))
		.collect()
}

/// Asserts `rule`'s selectors match exactly what `expected` (a flat selector
/// list) parses to, specificities included.
fn assert_selectors(rule: &StyleRule, expected: &str) {
	let want: Vec<_> = parse_selectors(expected)
		.expect(expected)
		.into_iter()
		.map(|s| {
			let specificity = s.specificity;
			(s, specificity)
		})
		.collect();
	assert_eq!(flat(rule), want, "{expected}");
}

/// The properties a rule declares, in order.
fn properties(rule: &StyleRule) -> Vec<Property> {
	rule.declarations.iter().map(|d| d.property).collect()
}

#[test]
fn nested_rules_flatten_in_source_order_with_trailing_declarations_last() {
	let sheet = parse(".card{color:red;\n.title{opacity:0}\n&.on{opacity:1}\nz-index:2}");
	let [parent, title, on, trailing] = sheet.rules.as_slice() else {
		panic!("four rules: {:#?}", sheet.rules);
	};
	assert_selectors(parent, ".card");
	assert_eq!(properties(parent), [Property::Color]);
	assert_selectors(title, ".card .title");
	assert_selectors(on, ".card.on");
	// Declarations after a nested rule are a rule of the parent's at their
	// place, so they come after (and beat) `.card.on`'s at equal specificity.
	assert_selectors(trailing, ".card");
	assert_eq!(properties(trailing), [Property::ZIndex]);
	let positions: Vec<_> = sheet.rules.iter().map(|r| (r.line, r.column)).collect();
	assert!(positions.is_sorted(), "{positions:?}");
}

#[test]
fn ampersand_forms_resolve_to_flat_selectors() {
	let sheet = parse(
		".a .b{>.c{color:red}+.d{color:red}~.e{color:red}&:hover::before{color:red}.ctx \
		 &{color:red}span&{color:red}&>&{color:red}}",
	);
	let selectors: Vec<&str> = vec![
		".a .b > .c",
		".a .b + .d",
		".a .b ~ .e",
		".a .b:hover::before",
		".ctx .a .b",
		".a span.b",
		".a .b > .a .b",
	];
	assert_eq!(sheet.rules.len(), selectors.len());
	for (rule, want) in sheet.rules.iter().zip(selectors) {
		assert_selectors(rule, want);
	}
}

#[test]
fn each_ampersand_takes_each_parent() {
	let sheet = parse(".a,.b{&+&{color:red}}");
	let [rule] = sheet.rules.as_slice() else {
		panic!("{:#?}", sheet.rules)
	};
	assert_selectors(rule, ".a+.a, .a+.b, .b+.a, .b+.b");
}

#[test]
fn ampersand_counts_as_the_most_specific_parent() {
	// As `:is(.a, #b) .c`: both expansions weigh (1, 1, 0), not `.a .c`'s (0, 2,
	// 0).
	let sheet = parse(".a,#b{.c{color:red}}");
	let [rule] = sheet.rules.as_slice() else {
		panic!("{:#?}", sheet.rules)
	};
	assert_eq!(rule.selectors.len(), 2);
	for selector in &rule.selectors {
		assert_eq!(selector.specificity, pack_specificity((1, 1, 0)));
	}
	// Two levels down, `&` is the parent rule's list, already weighed so.
	let sheet = parse(".a,#b{.c{.d{color:red}}}");
	let [rule] = sheet.rules.as_slice() else {
		panic!("{:#?}", sheet.rules)
	};
	assert!(
		rule
			.selectors
			.iter()
			.all(|s| s.specificity == pack_specificity((1, 2, 0)))
	);
}

#[test]
fn expansions_that_cannot_match_are_dropped() {
	let sheet = parse("div,span{span&{color:red}}");
	let [rule] = sheet.rules.as_slice() else {
		panic!("{:#?}", sheet.rules)
	};
	let [selector] = rule.selectors.as_slice() else {
		panic!("{:#?}", rule.selectors)
	};
	assert_eq!(selector.parts, parse_selectors("span").unwrap()[0].parts);
	// `span:is(div, span)`: the type written plus the parent's.
	assert_eq!(selector.specificity, pack_specificity((0, 0, 2)));

	// One-parent fast path drops impossible tag/id conflicts identically and
	// preserves compatible splices.
	for css in ["div{span&{color:red}}", "#a{#b&{color:red}}"] {
		let sheet = parse(css);
		let [rule] = sheet.rules.as_slice() else {
			panic!("{css}: {:#?}", sheet.rules)
		};
		assert!(rule.selectors.is_empty(), "{css}: {:?}", rule.selectors);
	}
	let sheet = parse("div{div&.active{color:red}}");
	let [rule] = sheet.rules.as_slice() else {
		panic!("{:#?}", sheet.rules)
	};
	let [selector] = rule.selectors.as_slice() else {
		panic!("{:#?}", rule.selectors)
	};
	assert_eq!(selector.parts, parse_selectors("div.active").unwrap()[0].parts);
	assert_eq!(selector.specificity, pack_specificity((0, 1, 2)));
}

#[test]
fn invalid_trailing_selector_rejects_whole_list() {
	let (sheet, errs) = stencil_css::parse_stylesheet(".a,.b,.c{& & &,> &{color:red}}", "test.css");
	assert!(sheet.rules.is_empty());
	assert!(!errs.is_empty());
	let (sheet, errs) =
		stencil_css::parse_stylesheet(".a,.b,.c{& & &,.ok,123bad{color:red}}", "test.css");
	assert!(sheet.rules.is_empty());
	assert!(!errs.is_empty());

	// Cloning a 32-compound parent for each of 32 drafts would allocate at
	// least 32 × 32 class strings before the invalid final selector is read.
	let css = format!("{}{{{}123bad{{color:red}}}}", ".a ".repeat(32), "&,".repeat(32));
	let allocations = crate::counted(|| {
		let (sheet, errs) = parse_stylesheet(&css, "test.css");
		assert!(sheet.rules.is_empty());
		assert!(!errs.is_empty());
	});
	assert!(allocations < 32 * 32, "{allocations} allocations");
}

#[test]
fn conflicting_selectors_do_not_retain_space_for_the_cartesian_product() {
	let parents = ["div"; 32].join(",");
	let children = ["span&"; 32].join(",");
	let sheet = parse(&format!("{parents}{{{children}{{color:red}}}}"));
	let rule = sheet.rules.into_iter().next().unwrap();
	let selectors = rule.selectors.into_vec();
	assert!(selectors.is_empty());
	assert!(selectors.capacity() <= 32, "{} slots retained", selectors.capacity());
}

#[test]
fn nested_media_combines_with_the_enclosing_conditions() {
	let sheet = parse(
		"@media (max-width:900px){.a{color:red;@media \
		 (max-width:600px){color:blue;.b{color:green}}}}@media (max-width:500px){@media \
		 (prefers-reduced-motion:reduce){.c{color:red}}}",
	);
	let media: Vec<_> = sheet.rules.iter().map(|r| r.media).collect();
	let narrow = |w| Some(MediaQuery { max_width: Some(w), ..MediaQuery::default() });
	assert_eq!(media, [
		narrow(900.0),
		narrow(600.0),
		narrow(600.0),
		Some(MediaQuery { max_width: Some(500.0), reduced_motion: true, ..MediaQuery::default() }),
	]);
	assert_selectors(&sheet.rules[1], ".a");
	assert_selectors(&sheet.rules[2], ".a .b");
}

#[test]
#[cfg(not(feature = "reduce-transparency"))]
fn transparency_media_without_feature_follows_no_preference() {
	let sheet = parse(
		"@media (prefers-reduced-transparency:reduce){.a{color:red}}
		 @media (prefers-reduced-transparency:no-preference){.b{color:red}}
		 @media (prefers-reduced-transparency:reduce){
		   @media (prefers-reduced-transparency:no-preference){.c{color:red}}
		 }",
	);
	let env = MediaEnv::default();
	assert!(!sheet.rules[0].media.unwrap().matches(&env));
	assert!(sheet.rules[1].media.unwrap().matches(&env));
	assert!(!sheet.rules[2].media.unwrap().matches(&env));
	assert!(!errors("@media (prefers-reduced-transparency:invalid){.a{color:red}}").is_empty());
}

#[test]
#[cfg(feature = "reduce-transparency")]
fn accessibility_media_preferences_match_both_states_and_contradictions() {
	let sheet = parse(
		"@media (prefers-reduced-transparency:reduce){.a{color:red}}
		 @media (prefers-reduced-transparency:no-preference){.b{color:red}}
		 @media (prefers-contrast:more){.c{color:red}}
		 @media (prefers-contrast:no-preference){.d{color:red}}
		 @media (prefers-contrast:more) and (prefers-contrast:no-preference){.e{color:red}}
		 @media (prefers-reduced-transparency:reduce){
		   @media (prefers-reduced-transparency:no-preference){.f{color:red}}
		 }
		 @media (max-width:600px) and (prefers-contrast:more){
		   @media (prefers-reduced-transparency:reduce){.g{color:red}}
		 }",
	);
	let matches = |width, transparency, contrast| {
		sheet
			.rules
			.iter()
			.map(|r| {
				r.media.unwrap().matches(&MediaEnv {
					width,
					height: 900.0,
					reduced_transparency: transparency,
					increased_contrast: contrast,
					..MediaEnv::default()
				})
			})
			.collect::<Vec<_>>()
	};
	assert_eq!(matches(500.0, false, false), [false, true, false, true, false, false, false]);
	assert_eq!(matches(500.0, true, true), [true, false, true, false, false, false, true]);
	assert_eq!(matches(800.0, true, true), [true, false, true, false, false, false, false]);
	assert_eq!(matches(500.0, true, false), [true, false, false, true, false, false, false]);
}

#[test]
fn color_scheme_media_matches_its_scheme_and_contradictions_never() {
	let sheet = parse(
		"@media (prefers-color-scheme:dark){.a{color:red}}
		 @media (prefers-color-scheme:light){.b{color:red}}
		 @media (prefers-color-scheme:dark){
		   @media (prefers-color-scheme:light){.c{color:red}}
		 }",
	);
	let matches = |color_scheme| {
		let env = MediaEnv { color_scheme, ..MediaEnv::default() };
		sheet
			.rules
			.iter()
			.map(|r| r.media.unwrap().matches(&env))
			.collect::<Vec<_>>()
	};
	assert_eq!(matches(Scheme::Dark), [true, false, false]);
	assert_eq!(matches(Scheme::Light), [false, true, false]);
}

#[test]
fn rules_without_declarations_file_nothing() {
	let sheet = parse(".a{.b{color:red}}.c{}");
	let [rule] = sheet.rules.as_slice() else {
		panic!("{:#?}", sheet.rules)
	};
	assert_selectors(rule, ".a .b");
}

#[test]
fn excessive_expansion_drops_the_whole_nested_list_but_not_its_siblings() {
	let src =
		format!(".a,.b {{ &.first, {} {{ color:red }} &.ok {{ color:blue }} }}", "& ".repeat(18));
	let (sheet, errors) = parse_stylesheet(&src, "t.css");
	assert_eq!(errors.len(), 1);
	assert_eq!(sheet.rules.len(), 1);
	assert_selectors(&sheet.rules[0], ".a.ok,.b.ok");
	let sheet = parse(".a .b { & + & > & { color:red } }");
	assert_selectors(&sheet.rules[0], ".a .b + .a .b > .a .b");
}

#[test]
fn nesting_limits_cover_the_whole_list_and_its_owned_payload() {
	let parents = (0..16)
		.map(|i| format!(".p{i}"))
		.collect::<Vec<_>>()
		.join(",");
	let large = "x".repeat(1100);
	for child in
		["& & & &, & & & &, & & & &", "& & & & a b c d e", &format!("& & & &:is([title='{large}'])")]
	{
		let src = format!("{parents} {{ {child} {{color:red}} .ok {{opacity:1}} }}");
		let (sheet, errors) = parse_stylesheet(&src, "t.css");
		assert_eq!(errors.len(), 1);
		assert!(errors[0].message.contains("too many selectors or parts"));
		assert_eq!(sheet.rules.len(), 1);
		assert_eq!(properties(&sheet.rules[0]), [Property::Opacity]);
	}
}

#[test]
fn invalid_nesting_is_reported_and_the_rest_applies() {
	for (src, needle) in [
		("&{color:red}", "`&`"),
		(".a{:is(&){color:red}}", "`&`"),
		(".a::before{.b{color:red}}", "pseudo-element"),
		(".a{>&{color:red}}", "combinator"),
		(".a{@keyframes k{from{opacity:0}}}", "@keyframes"),
	] {
		let errors = errors(src);
		assert_eq!(errors.len(), 1, "{src}: {errors:?}");
		assert!(errors[0].message.contains(needle), "{src}: {}", errors[0].message);
	}
	// A bad declaration or nested rule drops alone.
	let (sheet, errors) =
		parse_stylesheet(".a{nope:1;.b{color:red}%.c{color:red}opacity:0}", "t.css");
	assert_eq!(errors.len(), 2, "{errors:?}");
	let kept: Vec<_> = sheet.rules.iter().flat_map(properties).collect();
	assert_eq!(kept, [Property::Color, Property::Opacity]);
}
