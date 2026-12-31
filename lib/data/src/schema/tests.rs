use serde_json::{Value as Json, json};

use super::*;

/// Whether `instance` has no errors against `schema`.
fn valid(schema: &Schema, instance: &Json) -> bool {
	schema
		.validate(instance)
		.iter()
		.all(|p| p.severity == Severity::Warning)
}

/// A named schema and instances with whether each is valid, as the official
/// JSON-Schema-Test-Suite writes its cases.
type Case<'a> = (&'a str, Json, &'a [(Json, bool)]);

/// Runs `cases`.
fn suite(cases: &[Case<'_>]) {
	for (name, schema, tests) in cases {
		let compiled = Schema::new(schema.clone(), "https://example.com/root.json").unwrap();
		for (instance, expected) in *tests {
			assert_eq!(
				valid(&compiled, instance),
				*expected,
				"{name}: {instance} → {:?}",
				compiled.validate(instance)
			);
		}
	}
}

fn key(k: &str) -> Seg {
	Seg::key(k)
}

#[test]
fn schema_suite_types_enum_const() {
	suite(&[
		("integer", json!({"type": "integer"}), &[
			(json!(1), true),
			(json!(1.0), true),
			(json!(1.1), false),
			(json!("foo"), false),
			(json!(null), false),
		]),
		("type list", json!({"type": ["integer", "string"]}), &[
			(json!(1), true),
			(json!("a"), true),
			(json!(1.5), false),
			(json!({}), false),
		]),
		("number", json!({"type": "number"}), &[
			(json!(1), true),
			(json!(1.5), true),
			(json!("1"), false),
		]),
		("null", json!({"type": "null"}), &[(json!(null), true), (json!(0), false)]),
		("boolean", json!({"type": "boolean"}), &[(json!(true), true), (json!(0), false)]),
		("object", json!({"type": "object"}), &[(json!({}), true), (json!([]), false)]),
		("array", json!({"type": "array"}), &[(json!([]), true), (json!({}), false)]),
		("enum", json!({"enum": [1, 2, 3]}), &[(json!(1), true), (json!(4), false)]),
		("heterogeneous enum", json!({"enum": [6, "foo", [], true, {"foo": 12}]}), &[
			(json!([]), true),
			(json!(null), false),
			(json!({"foo": false}), false),
			(json!({"foo": 12}), true),
		]),
		("enum 1 is not true", json!({"enum": [1]}), &[(json!(1.0), true), (json!(true), false)]),
		("enum false is not 0", json!({"enum": [false]}), &[(json!(false), true), (json!(0), false)]),
		("const", json!({"const": 2}), &[(json!(2), true), (json!(5), false), (json!("a"), false)]),
		("const object", json!({"const": {"foo": "bar", "baz": "bax"}}), &[
			(json!({"baz": "bax", "foo": "bar"}), true),
			(json!({"foo": "bar"}), false),
		]),
		("true", json!(true), &[(json!(1), true), (json!({"a": []}), true)]),
		("false", json!(false), &[(json!(1), false), (json!(null), false)]),
	]);
}

#[test]
fn schema_suite_objects() {
	suite(&[
		(
			"additionalProperties false",
			json!({"properties": {"foo": {}, "bar": {}}, "patternProperties": {"^v": {}}, "additionalProperties": false}),
			&[
				(json!({"foo": 1}), true),
				(json!({"foo": 1, "bar": 2, "quux": "boo"}), false),
				(json!({"foo": 1, "vroom": 2}), true),
				(json!([1, 2]), true),
			],
		),
		(
			"additionalProperties schema",
			json!({"properties": {"foo": {}, "bar": {}}, "additionalProperties": {"type": "boolean"}}),
			&[
				(json!({"foo": 1, "bar": 2, "quux": true}), true),
				(json!({"foo": 1, "quux": 12}), false),
			],
		),
		("patternProperties", json!({"patternProperties": {"f.*o": {"type": "integer"}}}), &[
			(json!({"foo": 1}), true),
			(json!({"foo": "bar", "fooooo": 2}), false),
			(json!(["foo"]), true),
		]),
		("required", json!({"properties": {"foo": {}, "bar": {}}, "required": ["foo"]}), &[
			(json!({"foo": 1}), true),
			(json!({"bar": 1}), false),
			(json!([]), true),
			(json!(""), true),
		]),
		("minProperties", json!({"minProperties": 1}), &[
			(json!({}), false),
			(json!({"a": 1}), true),
		]),
		("maxProperties", json!({"maxProperties": 2}), &[
			(json!({"a": 1, "b": 2}), true),
			(json!({"a": 1, "b": 2, "c": 3}), false),
		]),
		("propertyNames", json!({"propertyNames": {"maxLength": 3}}), &[
			(json!({"f": {}, "foo": {}}), true),
			(json!({"foo": {}, "foobar": {}}), false),
		]),
		("propertyNames false", json!({"propertyNames": false}), &[
			(json!({}), true),
			(json!({"a": 1}), false),
		]),
		("dependentRequired", json!({"dependentRequired": {"bar": ["foo"]}}), &[
			(json!({}), true),
			(json!({"foo": 1}), true),
			(json!({"foo": 1, "bar": 2}), true),
			(json!({"bar": 2}), false),
		]),
		(
			"dependentSchemas",
			json!({"dependentSchemas": {"bar": {"properties": {"foo": {"type": "integer"}, "bar": {"type": "integer"}}}}}),
			&[
				(json!({"foo": 1, "bar": 2}), true),
				(json!({"foo": "quux"}), true),
				(json!({"foo": "quux", "bar": 2}), false),
			],
		),
		(
			"draft-7 dependencies",
			json!({
				"$schema": "http://json-schema.org/draft-07/schema#",
				"dependencies": {"bar": ["foo"], "baz": {"properties": {"foo": {"type": "integer"}}}}
			}),
			&[
				(json!({"bar": 2}), false),
				(json!({"foo": "q", "baz": 1}), false),
				(json!({"foo": 1, "baz": 1}), true),
			],
		),
	]);
}

#[test]
fn schema_suite_arrays() {
	suite(&[
		(
			"prefixItems and items false",
			json!({"prefixItems": [{"type": "integer"}, {"type": "string"}], "items": false}),
			&[
				(json!([1, "foo"]), true),
				(json!([1, "foo", true]), false),
				(json!([1]), true),
				(json!(["a", 1]), false),
			],
		),
		("items", json!({"items": {"type": "integer"}}), &[
			(json!([1, 2, 3]), true),
			(json!([1, "x"]), false),
			(json!({"foo": "bar"}), true),
		]),
		(
			"draft-7 items array",
			json!({
				"$schema": "http://json-schema.org/draft-07/schema#",
				"items": [{"type": "integer"}, {"type": "string"}],
				"additionalItems": false
			}),
			&[(json!([1, "a"]), true), (json!([1, "a", 2]), false)],
		),
		(
			"additionalItems schema",
			json!({"items": [{}], "additionalItems": {"type": "integer"}}),
			&[(json!([null, 2, 3, 4]), true), (json!([null, 2, 3, "foo"]), false)],
		),
		(
			"additionalItems without items array",
			json!({"$schema": "http://json-schema.org/draft-07/schema#", "items": {}, "additionalItems": false}),
			&[(json!([1, 2, 3]), true)],
		),
		("contains", json!({"contains": {"minimum": 5}}), &[
			(json!([3, 4, 5]), true),
			(json!([2, 3, 4]), false),
			(json!([]), false),
			(json!({}), true),
		]),
		("minContains", json!({"contains": {"const": 1}, "minContains": 2}), &[
			(json!([1]), false),
			(json!([1, 1]), true),
			(json!([1, 2, 1]), true),
		]),
		("maxContains", json!({"contains": {"const": 1}, "maxContains": 1}), &[
			(json!([1]), true),
			(json!([1, 1]), false),
		]),
		("minContains 0", json!({"contains": {"const": 1}, "minContains": 0}), &[
			(json!([]), true),
			(json!([2]), true),
		]),
		("minItems", json!({"minItems": 1}), &[
			(json!([1]), true),
			(json!([]), false),
			(json!(""), true),
		]),
		("maxItems", json!({"maxItems": 2}), &[(json!([1, 2]), true), (json!([1, 2, 3]), false)]),
		("uniqueItems", json!({"uniqueItems": true}), &[
			(json!([1, 2]), true),
			(json!([1, 1]), false),
			(json!([1, 1.0]), false),
			(json!([{"a": 1, "b": 2}, {"b": 2, "a": 1}]), false),
			(json!([[1], [true]]), true),
			(json!([0, false]), true),
			(json!(["foo", "bar", "foo"]), false),
		]),
	]);
}

#[test]
fn schema_suite_strings_and_numbers() {
	suite(&[
		("minLength", json!({"minLength": 2}), &[
			(json!("foo"), true),
			(json!("f"), false),
			(json!(1), true),
			(json!("💩"), false),
		]),
		("maxLength", json!({"maxLength": 2}), &[(json!("💩💩"), true), (json!("foo"), false)]),
		("pattern", json!({"pattern": "^a*$"}), &[
			(json!("aaa"), true),
			(json!("abc"), false),
			(json!(true), true),
		]),
		("pattern is not anchored", json!({"pattern": "a+"}), &[(json!("xxaayy"), true)]),
		("pattern the regex crate cannot compile", json!({"pattern": "(?=a)b"}), &[(
			json!("b"),
			true,
		)]),
		("minimum", json!({"minimum": 1.1}), &[
			(json!(1.1), true),
			(json!(0.6), false),
			(json!("x"), true),
		]),
		("maximum", json!({"maximum": 3.0}), &[(json!(3), true), (json!(3.5), false)]),
		("exclusiveMinimum", json!({"exclusiveMinimum": 1.1}), &[
			(json!(1.2), true),
			(json!(1.1), false),
		]),
		("exclusiveMaximum", json!({"exclusiveMaximum": 3.0}), &[
			(json!(2.2), true),
			(json!(3.0), false),
		]),
		(
			"draft-4 exclusiveMinimum",
			json!({"$schema": "http://json-schema.org/draft-04/schema#", "minimum": 1.1, "exclusiveMinimum": true}),
			&[(json!(1.1), false), (json!(1.2), true)],
		),
		(
			"draft-4 exclusiveMaximum",
			json!({"$schema": "http://json-schema.org/draft-04/schema#", "maximum": 3.0, "exclusiveMaximum": true}),
			&[(json!(3.0), false), (json!(2.9), true)],
		),
		("multipleOf", json!({"multipleOf": 2}), &[(json!(10), true), (json!(7), false)]),
		("multipleOf small", json!({"multipleOf": 0.0001}), &[
			(json!(0.0075), true),
			(json!(0.00751), false),
		]),
		("multipleOf 1.5", json!({"multipleOf": 1.5}), &[(json!(4.5), true), (json!(35), false)]),
		("multipleOf overflow", json!({"type": "integer", "multipleOf": 0.123_456_789}), &[(
			json!(1e308),
			false,
		)]),
	]);
}

#[test]
fn schema_suite_combinators() {
	suite(&[
		(
			"allOf",
			json!({"allOf": [
				{"properties": {"bar": {"type": "integer"}}, "required": ["bar"]},
				{"properties": {"foo": {"type": "string"}}, "required": ["foo"]}
			]}),
			&[
				(json!({"foo": "baz", "bar": 2}), true),
				(json!({"foo": "baz"}), false),
				(json!({"bar": 2}), false),
				(json!({"foo": "baz", "bar": "quux"}), false),
			],
		),
		("anyOf", json!({"anyOf": [{"type": "integer"}, {"minimum": 2}]}), &[
			(json!(1), true),
			(json!(2.5), true),
			(json!(3), true),
			(json!(1.5), false),
		]),
		("oneOf", json!({"oneOf": [{"type": "integer"}, {"minimum": 2}]}), &[
			(json!(1), true),
			(json!(2.5), true),
			(json!(3), false),
			(json!(1.5), false),
		]),
		("not", json!({"not": {"type": "integer"}}), &[(json!("foo"), true), (json!(1), false)]),
		(
			"if/then/else",
			json!({"if": {"exclusiveMaximum": 0}, "then": {"minimum": -10}, "else": {"multipleOf": 2}}),
			&[(json!(-1), true), (json!(-100), false), (json!(4), true), (json!(3), false)],
		),
		("if without then", json!({"if": {"const": 0}, "else": {"const": 1}}), &[
			(json!(0), true),
			(json!(1), true),
			(json!(2), false),
		]),
	]);
}

#[test]
fn schema_suite_references() {
	suite(&[
		(
			"recursive root ref",
			json!({"properties": {"foo": {"$ref": "#"}}, "additionalProperties": false}),
			&[
				(json!({"foo": false}), true),
				(json!({"foo": {"foo": false}}), true),
				(json!({"bar": false}), false),
				(json!({"foo": {"bar": false}}), false),
			],
		),
		(
			"ref chain",
			json!({"$defs": {"a": {"type": "integer"}, "b": {"$ref": "#/$defs/a"}, "c": {"$ref": "#/$defs/b"}}, "$ref": "#/$defs/c"}),
			&[(json!(5), true), (json!("a"), false)],
		),
		(
			"escaped pointers",
			json!({
				"$defs": {
					"tilde~field": {"type": "integer"},
					"slash/field": {"type": "integer"},
					"percent%field": {"type": "integer"}
				},
				"properties": {
					"tilde": {"$ref": "#/$defs/tilde~0field"},
					"slash": {"$ref": "#/$defs/slash~1field"},
					"percent": {"$ref": "#/$defs/percent%25field"}
				}
			}),
			&[
				(json!({"slash": "aoeu"}), false),
				(json!({"tilde": "aoeu"}), false),
				(json!({"percent": "aoeu"}), false),
				(json!({"slash": 123, "tilde": 1, "percent": 2}), true),
			],
		),
		(
			"$anchor",
			json!({"$ref": "#foo", "$defs": {"A": {"$anchor": "foo", "type": "integer"}}}),
			&[(json!(1), true), (json!("a"), false)],
		),
		(
			"draft-7 $id anchor",
			json!({
				"$schema": "http://json-schema.org/draft-07/schema#",
				"allOf": [{"$ref": "#foo"}],
				"definitions": {"A": {"$id": "#foo", "type": "integer"}}
			}),
			&[(json!(1), true), (json!("a"), false)],
		),
		(
			"$id changes the base",
			json!({
				"$id": "http://localhost:1234/root",
				"$ref": "http://localhost:1234/nested.json#foo",
				"$defs": {"A": {"$id": "nested.json", "$defs": {"B": {"$anchor": "foo", "type": "integer"}}}}
			}),
			&[(json!(1), true), (json!("a"), false)],
		),
		(
			"draft-4 id",
			json!({
				"$schema": "http://json-schema.org/draft-04/schema#",
				"id": "http://localhost:1234/d4/",
				"items": {"id": "folder/", "items": {"$ref": "item.json"}},
				"definitions": {"item": {"id": "folder/item.json", "type": "integer"}}
			}),
			&[(json!([[1]]), true), (json!([["a"]]), false)],
		),
		(
			"pointer to an unknown keyword",
			json!({"x-custom": {"thing": {"type": "string"}}, "$ref": "#/x-custom/thing"}),
			&[(json!("a"), true), (json!(1), false)],
		),
		(
			"ref beside keywords",
			json!({"$defs": {"a": {"type": "integer"}}, "$ref": "#/$defs/a", "maximum": 5}),
			&[(json!(3), true), (json!(7), false)],
		),
		(
			"$dynamicRef",
			json!({
				"$id": "https://test.json-schema.org/typical-dynamic-resolution/root",
				"$ref": "list",
				"$defs": {
					"foo": {"$dynamicAnchor": "items", "type": "string"},
					"list": {
						"$id": "list",
						"type": "array",
						"items": {"$dynamicRef": "#items"},
						"$defs": {"items": {"$dynamicAnchor": "items"}}
					}
				}
			}),
			&[(json!(["foo", "bar"]), true), (json!(["foo", 42]), false)],
		),
	]);
}

#[test]
fn schema_suite_unevaluated() {
	suite(&[
		(
			"unevaluatedProperties through allOf",
			json!({
				"type": "object",
				"properties": {"foo": {"type": "string"}},
				"allOf": [{"properties": {"bar": {"type": "string"}}}],
				"unevaluatedProperties": false
			}),
			&[
				(json!({"foo": "f", "bar": "b"}), true),
				(json!({"foo": "f", "bar": "b", "baz": "z"}), false),
			],
		),
		(
			"unevaluatedProperties through anyOf",
			json!({
				"properties": {"foo": {}},
				"anyOf": [
					{"properties": {"bar": {"const": "bar"}}, "required": ["bar"]},
					{"properties": {"baz": {"const": "baz"}}, "required": ["baz"]}
				],
				"unevaluatedProperties": false
			}),
			&[
				(json!({"foo": 1, "bar": "bar"}), true),
				(json!({"foo": 1, "bar": "bar", "baz": "not"}), false),
			],
		),
		(
			"unevaluatedProperties through if/then/else",
			json!({
				"if": {"properties": {"foo": {"const": "then"}}, "required": ["foo"]},
				"then": {"properties": {"bar": {"type": "string"}}, "required": ["bar"]},
				"else": {"properties": {"baz": {"type": "string"}}, "required": ["baz"]},
				"unevaluatedProperties": false
			}),
			&[
				(json!({"foo": "then", "bar": "bar"}), true),
				(json!({"foo": "then", "bar": "bar", "baz": "baz"}), false),
				(json!({"baz": "baz"}), true),
				(json!({"foo": "else", "baz": "baz"}), false),
			],
		),
		(
			"unevaluatedProperties through $ref",
			json!({
				"$ref": "#/$defs/bar",
				"properties": {"foo": {"type": "string"}},
				"unevaluatedProperties": false,
				"$defs": {"bar": {"properties": {"bar": {"type": "string"}}}}
			}),
			&[
				(json!({"foo": "f", "bar": "b"}), true),
				(json!({"foo": "f", "bar": "b", "baz": "z"}), false),
			],
		),
		(
			"unevaluatedItems",
			json!({
				"prefixItems": [{"type": "string"}],
				"allOf": [{"prefixItems": [true, {"type": "number"}]}],
				"unevaluatedItems": false
			}),
			&[(json!(["foo", 42]), true), (json!(["foo", 42, true]), false)],
		),
		(
			"unevaluatedItems after items",
			json!({"items": {"type": "number"}, "unevaluatedItems": {"type": "string"}}),
			&[(json!([5, 6]), true)],
		),
		(
			"unevaluatedItems and contains",
			json!({"contains": {"type": "string"}, "unevaluatedItems": {"type": "number"}}),
			&[(json!([1, "a", 2]), true), (json!(["a", true]), false)],
		),
	]);
}

#[test]
fn schema_discarded_failures_do_not_spend_the_issue_budget() {
	let required: Vec<_> = (0..4097).map(|i| format!("p{i}")).collect();
	for keyword in ["anyOf", "oneOf"] {
		let schema = Schema::new(json!({(keyword): [{"required": required}, {"properties":{"ok":true}}], "unevaluatedProperties":false}), "mem://root").unwrap();
		assert!(schema.validate(&json!({"ok":true})).is_empty());
	}
}

#[test]
fn schema_counts_each_invalid_property_name_once() {
	let schema = Schema::new(json!({"propertyNames":{"pattern":"^valid$"}}), "mem://root").unwrap();
	let value = Json::Object((0..4096).map(|i| (format!("k{i}"), Json::Null)).collect());
	let problems = schema.validate(&value);
	assert_eq!(problems.len(), 4096);
	assert!(
		problems
			.iter()
			.all(|p| p.key && p.message.contains("Invalid property name"))
	);
}

#[test]
fn schema_rename_follows_the_shorter_path_to_a_shared_definition() {
	let short = json!({"$ref":"#/$defs/common"});
	let mut long = short.clone();
	for _ in 0..30 {
		long = json!({"allOf":[long]});
	}
	let schema = Schema::new(json!({"$defs":{"common":{"allOf":[{"properties":{"port":true}}]}},"allOf":[long, short], "additionalProperties":false}),"mem://root").unwrap();
	let problems = schema.validate(&json!({"portt":1}));
	assert_eq!(problems[0].fix, Some(Fix::Rename("port".to_owned())));
}

#[test]
fn schema_shared_branches_report_incomplete_validation_once() {
	let mut defs = json!({"leaf": {"type": "string"}});
	let mut branch = json!({"$ref": "#/$defs/leaf"});
	for i in 0..16 {
		let name = format!("level{i}");
		defs[&name] = json!({"allOf": [branch, branch]});
		branch = json!({"$ref": format!("#/$defs/{name}")});
	}
	let schema = Schema::new(json!({"$defs": defs, "not": branch}), "mem://root").unwrap();
	// A failed inner check must not turn into success through `not`.
	let value = json!("text");
	assert!(!schema.store.is_valid(schema.root, &value));
	let problems = schema.validate(&value);
	assert_eq!(problems.len(), 1);
	assert!(problems[0].message.contains("validation stopped"));
	let failing = Schema::new(json!({"$defs": defs, "allOf": [branch]}), "mem://root").unwrap();
	let problems = failing.validate(&json!(1));
	assert!(
		problems
			.iter()
			.any(|p| p.message.contains("validation stopped"))
	);
	assert!(problems.iter().any(|p| p.message.contains("string")));
}

#[test]
fn schema_references_across_documents() {
	let root = json!({
		"type": "object",
		"properties": {
			"port": {"$ref": "defs.json#/$defs/port"},
			"host": {"$ref": "https://other.org/host.json"}
		}
	});
	let mut schema = Schema::new(root, "https://example.com/schemas/app.json").unwrap();
	assert_eq!(schema.missing(), [
		"https://example.com/schemas/defs.json",
		"https://other.org/host.json"
	]);
	// Unreachable references accept anything.
	assert!(schema.validate(&json!({"port": "x", "host": 1})).is_empty());

	schema
		.add(
			"https://example.com/schemas/defs.json",
			json!({"$defs": {"port": {"type": "integer", "maximum": 65535}}}),
		)
		.unwrap();
	assert_eq!(schema.missing(), ["https://other.org/host.json"]);
	let problems = schema.validate(&json!({"port": 70000, "host": 1}));
	assert_eq!(problems.len(), 1);
	assert_eq!(problems[0].path, [key("port")]);
	assert_eq!(problems[0].message, "Must be at most 65535");

	// A document naming another `$id` answers both.
	schema
		.add(
			"https://other.org/host.json",
			json!({"$id": "https://other.org/host", "type": "string"}),
		)
		.unwrap();
	assert!(schema.missing().is_empty());
	assert_eq!(schema.validate(&json!({"host": 1}))[0].message, "Must be a string");

	// File paths resolve as paths.
	let local =
		Schema::new(json!({"$ref": "./common/defs.json#/a"}), "/w/schemas/app.json").unwrap();
	assert_eq!(local.missing(), ["/w/schemas/common/defs.json"]);

	assert!(matches!(Schema::new(json!("nope"), "x.json"), Err(SchemaError::Invalid(_))));
	assert!(
		Schema::new(json!({}), "x.json")
			.unwrap()
			.missing()
			.is_empty()
	);
}

#[test]
fn schema_dynamic_scopes_across_documents() {
	for (draft, anchor, reference) in [
		("https://json-schema.org/draft/2020-12/schema", json!({"$dynamicAnchor": "node"}), "#node"),
		("https://json-schema.org/draft/2019-09/schema", json!({"$recursiveAnchor": true}), "#"),
	] {
		let mut strict = json!({
			"$schema": draft,
			"$id": "http://localhost:1234/strict-tree.json",
			"$ref": "tree.json",
			"unevaluatedProperties": false
		});
		let mut tree = json!({
			"$schema": draft,
			"$id": "http://localhost:1234/tree.json",
			"type": "object",
			"properties": {"data": true, "children": {"type": "array", "items": {}}}
		});
		let key = if reference == "#" {
			"$recursiveRef"
		} else {
			"$dynamicRef"
		};
		tree["properties"]["children"]["items"] = json!({key: reference});
		for doc in [&mut strict, &mut tree] {
			doc.as_object_mut()
				.unwrap()
				.extend(anchor.as_object().unwrap().clone());
		}
		let mut schema = Schema::new(strict, "http://localhost:1234/strict-tree.json").unwrap();
		assert_eq!(schema.missing(), ["http://localhost:1234/tree.json"]);
		schema.add("http://localhost:1234/tree.json", tree).unwrap();
		assert!(valid(&schema, &json!({"children": [{"data": 1}]})), "{draft}");
		let problems = schema.validate(&json!({"children": [{"daat": 1}]}));
		assert_eq!(problems.len(), 1, "{draft}: {problems:?}");
		assert_eq!(problems[0].path, [key_seg("children"), Seg::Index(0), key_seg("daat")]);
		assert!(problems[0].key);
		assert_eq!(problems[0].fix, Some(Fix::Rename("data".to_owned())));
	}
}

fn key_seg(k: &str) -> Seg {
	Seg::key(k)
}

/// A schema shaped like `SchemaStore`'s `tsconfig.json`.
fn tsconfig() -> Schema {
	let targets = [
		"ES3", "ES5", "ES2015", "ES2016", "ES2017", "ES2018", "ES2019", "ES2020", "ES2021", "ES2022",
		"ES2023", "ESNext",
	];
	Schema::new(
		json!({
			"$schema": "http://json-schema.org/draft-04/schema#",
			"title": "JSON schema for the TypeScript compiler's configuration file",
			"definitions": {
				"compilerOptionsDefinition": {
					"properties": {
						"compilerOptions": {
							"type": "object",
							"description": "Instructs the TypeScript compiler how to compile .ts files.",
							"properties": {
								"target": {
									"description": "Set the JavaScript language version for emitted JavaScript and include compatible library declarations.\n\nSee more: https://www.typescriptlang.org/tsconfig#target",
									"type": "string",
									"default": "ES5",
									"enum": targets
								},
								"module": {"type": "string", "enum": ["CommonJS", "ESNext", "NodeNext", "Preserve"]},
								"moduleResolution": {
									"type": "string",
									"markdownDescription": "Specify how TypeScript looks up a file from a given module specifier.\n\nSee more: [moduleResolution](https://www.typescriptlang.org/tsconfig#moduleResolution)",
									"enum": ["Classic", "Node", "Node16", "NodeNext", "Bundler"]
								},
								"jsx": {
									"anyOf": [
										{"const": "preserve", "description": "Keep the JSX as part of the output."},
										{"const": "react", "description": "Emit .js files with JSX changed to React.createElement."},
										{"const": "react-jsx"}
									]
								},
								"strict": {"type": "boolean", "default": false, "description": "Enable all strict type-checking options."},
								"out": {"type": "string", "deprecated": true, "description": "Deprecated. Use outFile instead."},
								"paths": {"type": "object", "additionalProperties": {"type": "array", "items": {"type": "string"}}}
							},
							"additionalProperties": false
						}
					}
				},
				"filesDefinition": {
					"properties": {"files": {"type": "array", "items": {"type": "string"}, "uniqueItems": true}}
				},
				"includeDefinition": {
					"properties": {"include": {"type": "array", "items": {"type": "string"}}}
				},
				"extendsDefinition": {
					"properties": {"extends": {"type": ["string", "array"], "description": "Path to base configuration file to inherit from."}}
				}
			},
			"type": "object",
			"allOf": [
				{"$ref": "#/definitions/compilerOptionsDefinition"},
				{"$ref": "#/definitions/filesDefinition"},
				{"$ref": "#/definitions/includeDefinition"},
				{"$ref": "#/definitions/extendsDefinition"}
			]
		}),
		"https://json.schemastore.org/tsconfig.json",
	)
	.unwrap()
}

#[test]
fn schema_problems_messages_and_fixes() {
	let schema = tsconfig();
	let instance = json!({
		"extends": "./tsconfig.base.json",
		"compilerOptions": {
			"target": "ES2O22",
			"moduleResolutionn": "bundler",
			"out": "x.js",
			"strict": "yes",
			"Module": "ESNext",
			"jsx": "reac"
		},
		"files": ["a.ts", "a.ts"],
		"include": "src"
	});
	let problems = schema.validate(&instance);
	let co = |k: &str| vec![key("compilerOptions"), key(k)];
	let expected = [
		Problem {
			path:     co("target"),
			key:      false,
			message:  "Expected one of: ES3, ES5, ES2015, ES2016, ES2017, ES2018, …".to_owned(),
			severity: Severity::Error,
			fix:      Some(Fix::Value(json!("ES2022"))),
		},
		Problem {
			path:     co("moduleResolutionn"),
			key:      true,
			message:  "Unknown property `moduleResolutionn`".to_owned(),
			severity: Severity::Error,
			fix:      Some(Fix::Rename("moduleResolution".to_owned())),
		},
		Problem {
			path:     co("out"),
			key:      true,
			message:  "`out` is deprecated".to_owned(),
			severity: Severity::Warning,
			fix:      None,
		},
		Problem {
			path:     co("strict"),
			key:      false,
			message:  "Must be a boolean".to_owned(),
			severity: Severity::Error,
			fix:      None,
		},
		Problem {
			path:     co("Module"),
			key:      true,
			message:  "Unknown property `Module`".to_owned(),
			severity: Severity::Error,
			fix:      Some(Fix::Rename("module".to_owned())),
		},
		Problem {
			path:     co("jsx"),
			key:      false,
			message:  "Expected one of: preserve, react, react-jsx".to_owned(),
			severity: Severity::Error,
			fix:      Some(Fix::Value(json!("react"))),
		},
		Problem {
			path:     vec![key("files"), Seg::Index(1)],
			key:      false,
			message:  "Repeats item 0".to_owned(),
			severity: Severity::Error,
			fix:      None,
		},
		Problem {
			path:     vec![key("include")],
			key:      false,
			message:  "Must be an array".to_owned(),
			severity: Severity::Error,
			fix:      None,
		},
	];
	assert_eq!(problems, expected);

	// No rename onto a property the object already has; nothing close, no fix.
	let problems =
		schema.validate(&json!({"compilerOptions": {"strict": true, "strictt": true, "zzzzzz": 1}}));
	assert_eq!(problems.len(), 2);
	assert_eq!(problems[0].fix, None);
	assert_eq!(problems[1].fix, None);
}

#[test]
fn schema_describe_tsconfig() {
	let schema = tsconfig();
	let instance =
		json!({"extends": "./base.json", "compilerOptions": {"target": "ES2022", "jsx": "react"}});

	let target = schema.describe(&instance, &[key("compilerOptions"), key("target")]);
	assert_eq!(
		target.description.as_deref(),
		Some(
			"Set the JavaScript language version for emitted JavaScript and include compatible \
			 library declarations."
		)
	);
	assert_eq!(target.link.as_deref(), Some("https://www.typescriptlang.org/tsconfig#target"));
	assert_eq!(target.types, [Type::String]);
	assert_eq!(target.choices.len(), 12);
	assert_eq!(target.choices[9], json!("ES2022"));
	assert_eq!(target.default, Some(json!("ES5")));

	let resolution = schema.describe(&instance, &[key("compilerOptions"), key("moduleResolution")]);
	assert_eq!(
		resolution.description.as_deref(),
		Some("Specify how TypeScript looks up a file from a given module specifier.")
	);
	assert_eq!(
		resolution.link.as_deref(),
		Some("https://www.typescriptlang.org/tsconfig#moduleResolution")
	);

	// Choices from `anyOf` consts, set or not.
	for instance in [&instance, &json!({})] {
		let jsx = schema.describe(instance, &[key("compilerOptions"), key("jsx")]);
		assert_eq!(jsx.choices, [json!("preserve"), json!("react"), json!("react-jsx")]);
	}

	let options = schema.describe(&instance, &[key("compilerOptions")]);
	assert!(!options.open);
	assert_eq!(options.types, [Type::Object]);
	let names: Vec<&str> = options.properties.iter().map(|p| p.name.as_str()).collect();
	assert_eq!(names, ["target", "module", "moduleResolution", "jsx", "strict", "out", "paths"]);
	let out = &options.properties[5];
	assert!(out.deprecated);
	assert_eq!(out.types, [Type::String]);
	let strict = &options.properties[4];
	assert_eq!(strict.description.as_deref(), Some("Enable all strict type-checking options."));
	assert_eq!(strict.types, [Type::Boolean]);

	// The root merges its `allOf` parts.
	let root = schema.describe(&instance, &[]);
	let names: Vec<&str> = root.properties.iter().map(|p| p.name.as_str()).collect();
	assert_eq!(names, ["compilerOptions", "files", "include", "extends"]);
	assert!(root.open);
	assert_eq!(root.properties[3].types, [Type::String, Type::Array]);

	// `paths` members are arrays of strings, though none exists yet.
	let alias = schema.describe(&instance, &[
		key("compilerOptions"),
		key("paths"),
		key("@/*"),
		Seg::Index(0),
	]);
	assert_eq!(alias.types, [Type::String]);
}

/// A schema shaped like `SchemaStore`'s GitHub workflow schema.
fn workflow() -> Schema {
	Schema::new(
		json!({
			"$schema": "http://json-schema.org/draft-07/schema#",
			"definitions": {
				"step": {
					"type": "object",
					"properties": {
						"name": {"type": "string", "description": "A name for your step"},
						"uses": {"type": "string"},
						"run": {"type": "string"},
						"with": {"type": "object"}
					},
					"oneOf": [{"required": ["uses"]}, {"required": ["run"]}],
					"additionalProperties": false
				},
				"normalJob": {
					"type": "object",
					"properties": {
						"runs-on": {
							"description": "The type of machine to run the job on.",
							"anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]
						},
						"steps": {"type": "array", "items": {"$ref": "#/definitions/step"}},
						"needs": {"type": "array"}
					},
					"required": ["runs-on"],
					"additionalProperties": false
				},
				"reusableJob": {
					"type": "object",
					"properties": {
						"uses": {"type": "string", "pattern": "^.+/.+@.+$"},
						"with": {"type": "object"},
						"secrets": {}
					},
					"required": ["uses"],
					"additionalProperties": false
				},
				"event": {"type": "string", "enum": ["push", "pull_request", "workflow_dispatch"]}
			},
			"type": "object",
			"properties": {
				"name": {"type": "string"},
				"on": {
					"oneOf": [
						{"$ref": "#/definitions/event"},
						{"type": "array", "items": {"$ref": "#/definitions/event"}},
						{"type": "object", "properties": {"push": {}, "pull_request": {}}, "additionalProperties": false}
					]
				},
				"jobs": {
					"type": "object",
					"patternProperties": {
						"^[_a-zA-Z][a-zA-Z0-9_-]*$": {
							"oneOf": [{"$ref": "#/definitions/normalJob"}, {"$ref": "#/definitions/reusableJob"}]
						}
					},
					"minProperties": 1,
					"additionalProperties": false
				}
			},
			"required": ["on", "jobs"],
			"additionalProperties": false
		}),
		"https://json.schemastore.org/github-workflow.json",
	)
	.unwrap()
}

#[test]
fn schema_one_of_reports_the_best_branch() {
	let schema = workflow();
	let good = json!({
		"name": "ci",
		"on": "push",
		"jobs": {
			"build": {"runs-on": "ubuntu-latest", "steps": [{"uses": "actions/checkout@v4"}, {"name": "t", "run": "cargo test"}]},
			"deploy": {"uses": "org/repo/.github/workflows/d.yml@main", "with": {}}
		}
	});
	assert_eq!(schema.validate(&good), []);

	let bad = json!({
		"on": "pus",
		"jobs": {
			"build": {"runs-on": 5, "steps": [{"uses": "x", "run": "y"}]},
			"9bad": {}
		}
	});
	let problems = schema.validate(&bad);
	let problems: Vec<(Vec<Seg>, &str)> = problems
		.iter()
		.map(|p| (p.path.clone(), p.message.as_str()))
		.collect();
	assert_eq!(problems, [
		(vec![key("on")], "Expected one of: push, pull_request, workflow_dispatch"),
		(vec![key("jobs"), key("build"), key("runs-on")], "Must be a string or an array"),
		(
			vec![key("jobs"), key("build"), key("steps"), Seg::Index(0)],
			"Matches more than one of the allowed forms"
		),
		(vec![key("jobs"), key("9bad")], "Unknown property `9bad`"),
	]);
	assert_eq!(schema.validate(&bad)[0].fix, Some(Fix::Value(json!("push"))));
}

#[test]
fn schema_describe_workflow() {
	let schema = workflow();
	let instance = json!({
		"on": "push",
		"jobs": {
			"build": {"runs-on": "ubuntu-latest", "steps": [{"uses": "actions/checkout@v4"}, {"run": "make"}]},
			"deploy": {"uses": "org/repo/.github/workflows/d.yml@main"}
		}
	});
	let step = schema.describe(&instance, &[key("jobs"), key("build"), key("steps"), Seg::Index(1)]);
	let names: Vec<&str> = step.properties.iter().map(|p| p.name.as_str()).collect();
	assert_eq!(names, ["name", "uses", "run", "with"]);
	assert_eq!(step.properties[0].description.as_deref(), Some("A name for your step"));
	assert!(!step.open);

	let on = schema.describe(&instance, &[key("on")]);
	assert_eq!(on.choices, [json!("push"), json!("pull_request"), json!("workflow_dispatch")]);

	let build = schema.describe(&instance, &[key("jobs"), key("build")]);
	let names: Vec<&str> = build.properties.iter().map(|p| p.name.as_str()).collect();
	assert_eq!(names, ["runs-on", "steps", "needs"]);
	assert!(build.properties[0].required);
	assert_eq!(
		build.properties[0].description.as_deref(),
		Some("The type of machine to run the job on.")
	);
	assert_eq!(build.properties[0].types, [Type::String, Type::Array]);

	let deploy = schema.describe(&instance, &[key("jobs"), key("deploy")]);
	let names: Vec<&str> = deploy.properties.iter().map(|p| p.name.as_str()).collect();
	assert_eq!(names, ["uses", "with", "secrets"]);

	// A job not written yet could be either.
	let new = schema.describe(&instance, &[key("jobs"), key("test")]);
	assert_eq!(new.properties.len(), 6);

	// A job mid-edit takes the branch it fails least.
	let editing = json!({"on": "push", "jobs": {"build": {"runs-on": "x", "stepz": []}}});
	let build = schema.describe(&editing, &[key("jobs"), key("build")]);
	assert_eq!(build.properties[0].name, "runs-on");
	assert_eq!(build.properties.len(), 3);
}

#[test]
fn schema_problems_in_document_order() {
	let schema = Schema::new(
		json!({
			"allOf": [
				{"properties": {"b": {"type": "string"}}},
				{"properties": {"a": {"type": "string"}}},
				{"properties": {"c": {"type": "string"}}, "required": ["d"]}
			]
		}),
		"x.json",
	)
	.unwrap();
	let problems = schema.validate(&json!({"c": 1, "a": 1, "b": 1}));
	let paths: Vec<Vec<Seg>> = problems.iter().map(|p| p.path.clone()).collect();
	assert_eq!(paths, [vec![], vec![key("c")], vec![key("a")], vec![key("b")]]);
	assert_eq!(problems[0].message, "Missing property `d`");
}

#[test]
fn schema_validates_a_megabyte_quickly() {
	let schema = workflow();
	let step = json!({"name": "build the thing", "run": "cargo build --release --workspace", "with": {"a": 1}});
	let steps: Vec<Json> = (0..1000).map(|_| step.clone()).collect();
	let mut jobs = serde_json::Map::new();
	for i in 0..12 {
		jobs.insert(format!("job{i}"), json!({"runs-on": "ubuntu-latest", "steps": steps}));
	}
	let instance = json!({"on": ["push"], "jobs": jobs});
	assert!(instance.to_string().len() > 1_000_000);
	let started = std::time::Instant::now();
	assert_eq!(schema.validate(&instance), []);
	let elapsed = started.elapsed();
	// Release builds take a fraction of this; debug ones stay well within it.
	assert!(elapsed.as_secs() < 5, "{elapsed:?}");
}
