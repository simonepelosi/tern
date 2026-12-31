use serde_json::json;

use super::{bson::decimal128, decode};
use crate::{Format, NodeId, Seg, Tree, Value};

fn h(hex: &str) -> Vec<u8> {
	let hex: String = hex.split_whitespace().collect();
	(0..hex.len())
		.step_by(2)
		.map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
		.collect()
}

fn other(tag: &str, text: &str) -> Value {
	Value::Other { tag: tag.to_owned(), text: text.to_owned() }
}

fn clean(bytes: &[u8], format: Format) -> Tree {
	let tree = decode(bytes, format);
	assert!(tree.errors.is_empty(), "{:?}: {:?}", bytes, tree.errors);
	tree
}

/// RFC 8949 Appendix A, scalars.
#[test]
fn cbor_appendix_a_scalars() {
	let s = |s: &str| Value::Str(s.to_owned());
	let n = |s: &str| Value::Number(s.to_owned());
	let date = "2013-03-21T20:04:00Z";
	let cases = [
		("00", Value::Int(0)),
		("17", Value::Int(23)),
		("1818", Value::Int(24)),
		("1903e8", Value::Int(1000)),
		("1b000000e8d4a51000", Value::Int(1_000_000_000_000)),
		("1bffffffffffffffff", n("18446744073709551615")),
		("c249010000000000000000", n("18446744073709551616")),
		("3bffffffffffffffff", n("-18446744073709551616")),
		("c349010000000000000000", n("-18446744073709551617")),
		("20", Value::Int(-1)),
		("3903e7", Value::Int(-1000)),
		("f90000", Value::Float(0.0)),
		("f93c00", Value::Float(1.0)),
		("fb3ff199999999999a", Value::Float(1.1)),
		("f93e00", Value::Float(1.5)),
		("f97bff", Value::Float(65504.0)),
		("fa47c35000", Value::Float(100_000.0)),
		("fa7f7fffff", Value::Float(f32::MAX.into())),
		("fb7e37e43c8800759c", Value::Float(1.0e300)),
		("f90001", Value::Float(5.960464477539063e-8)),
		("f90400", Value::Float(0.00006103515625)),
		("f9c400", Value::Float(-4.0)),
		("f97c00", Value::Float(f64::INFINITY)),
		("f9fc00", Value::Float(f64::NEG_INFINITY)),
		("fa7f800000", Value::Float(f64::INFINITY)),
		("f4", Value::Bool(false)),
		("f5", Value::Bool(true)),
		("f6", Value::Null),
		("f7", other("undefined", "undefined")),
		("f0", other("simple", "simple(16)")),
		("f8ff", other("simple", "simple(255)")),
		("c074323031332d30332d32315432303a30343a30305a", Value::Date(date.to_owned())),
		("c11a514b67b0", Value::Date(date.to_owned())),
		("c1fb41d452d9ec200000", Value::Date("2013-03-21T20:04:00.5Z".to_owned())),
		("d74401020304", other("tag 23", "h'01020304'")),
		("d818456449455446", other("tag 24", "h'6449455446'")),
		(
			"d82076687474703a2f2f7777772e6578616d706c652e636f6d",
			other("tag 32", "http://www.example.com"),
		),
		("40", Value::Bytes(Vec::new())),
		("4401020304", Value::Bytes(vec![1, 2, 3, 4])),
		("60", s("")),
		("6161", s("a")),
		("6449455446", s("IETF")),
		("62225c", s("\"\\")),
		("62c3bc", s("\u{fc}")),
		("63e6b0b4", s("\u{6c34}")),
		("64f0908591", s("\u{10151}")),
		("5f42010243030405ff", Value::Bytes(vec![1, 2, 3, 4, 5])),
		("7f657374726561646d696e67ff", s("streaming")),
		(
			"d8255000112233445566778899aabbccddeeff",
			other("UUID", "00112233-4455-6677-8899-aabbccddeeff"),
		),
		("d9d9f71864", Value::Int(100)),
	];
	for (hex, value) in cases {
		let bytes = h(hex);
		let tree = clean(&bytes, Format::Cbor);
		assert_eq!(tree.root().value, value, "{hex}");
		assert_eq!(tree.root().span, 0..bytes.len(), "{hex}");
		assert!(!tree.stream);
	}
	let nan = clean(&h("f97e00"), Format::Cbor);
	assert!(matches!(nan.root().value, Value::Float(f) if f.is_nan()));
}

/// RFC 8949 Appendix A, arrays and maps (definite and indefinite).
#[test]
fn cbor_appendix_a_containers() {
	let one_to_25: Vec<u32> = (1..=25).collect();
	let nested = json!([1, [2, 3], [4, 5]]);
	let ab = json!({"a": 1, "b": [2, 3]});
	let cases = [
		("80", json!([])),
		("83010203", json!([1, 2, 3])),
		("8301820203820405", nested.clone()),
		("98190102030405060708090a0b0c0d0e0f101112131415161718181819", json!(one_to_25)),
		("a0", json!({})),
		("a201020304", json!({"1": 2, "3": 4})),
		("a26161016162820203", ab.clone()),
		("826161a161626163", json!(["a", {"b": "c"}])),
		(
			"a56161614161626142616361436164614461656145",
			json!({"a": "A", "b": "B", "c": "C", "d": "D", "e": "E"}),
		),
		("9fff", json!([])),
		("9f018202039f0405ffff", nested.clone()),
		("9f01820203820405ff", nested.clone()),
		("83018202039f0405ff", nested.clone()),
		("83019f0203ff820405", nested),
		("9f0102030405060708090a0b0c0d0e0f101112131415161718181819ff", json!(one_to_25)),
		("bf61610161629f0203ffff", ab),
		("826161bf61626163ff", json!(["a", {"b": "c"}])),
		("bf6346756ef563416d7421ff", json!({"Fun": true, "Amt": -2})),
	];
	for (hex, expected) in cases {
		let tree = clean(&h(hex), Format::Cbor);
		assert_eq!(tree.to_json(NodeId::ROOT), expected, "{hex}");
	}
	let tree = clean(&h("a26161016162820203"), Format::Cbor);
	let b = tree.find(&[Seg::key("b")]).unwrap();
	let node = tree.node(b);
	assert_eq!(
		(node.key.as_ref().unwrap().span.clone(), node.entry.clone(), node.span.clone()),
		(4..6, 4..9, 6..9)
	);
	let keys = clean(&h("a2 820102 03 f5 04"), Format::Cbor);
	let names: Vec<_> = keys
		.root()
		.children
		.iter()
		.map(|&c| keys.node(c).name().unwrap())
		.collect();
	assert_eq!(names, ["[1, 2]", "true"]);
}

#[test]
fn container_keys_keep_nested_members_and_following_siblings() {
	let name = r#"[[], {"{\"k\": 1}": ["x", {}]}, [1], []]"#;
	for (format, bytes) in [
		(Format::Cbor, h("a2 84 80 a1 a1 616b 01 82 6178 a0 8101 80 07 6162 08")),
		(Format::MsgPack, h("82 94 90 81 81 a16b 01 92 a178 80 9101 90 07 a162 08")),
	] {
		let tree = clean(&bytes, format);
		assert_eq!(tree.to_json(NodeId::ROOT), json!({ (name): 7, "b": 8 }));
		let node = tree.node(tree.find(&[Seg::key(name)]).unwrap());
		assert_eq!(node.key.as_ref().unwrap().span, 1..15);
		assert_eq!(node.entry, 1..16);
		assert_eq!(node.span, 15..16);
	}
}

#[test]
fn wide_array_keys_keep_all_items() {
	let name = format!("[{}[]]", "[], ".repeat(511));
	for (format, mut bytes, empty) in
		[(Format::Cbor, h("a1 99 0200"), 0x80), (Format::MsgPack, h("81 dc 0200"), 0x90)]
	{
		bytes.extend([empty; 512]);
		bytes.push(5);
		let tree = clean(&bytes, format);
		let node = tree.node(tree.find(&[Seg::key(&name)]).unwrap());
		assert_eq!(node.value, Value::Int(5));
	}
}

#[test]
fn repeatedly_quoted_map_keys_fall_back_to_their_full_encoding() {
	for (format, pair, single) in [(Format::Cbor, 0xa2, 0xa1), (Format::MsgPack, 0x82, 0x81)] {
		let mut bytes = vec![pair];
		for n in [1, 2] {
			bytes.extend([single; 9]);
			bytes.push(n);
			bytes.extend([0; 9]);
			bytes.push(n);
		}
		let tree = clean(&bytes, format);
		let json = tree.to_json(NodeId::ROOT);
		for (i, expected) in [1, 2].into_iter().enumerate() {
			let key = tree.node(tree.root().children[i]).key.as_ref().unwrap();
			assert_eq!(h(key.name.strip_prefix("~key:").unwrap()), bytes[key.span.clone()]);
			assert_eq!(json[&key.name], expected);
		}
	}
}

#[test]
fn encoded_key_and_identically_spelled_text_both_survive() {
	for (format, pair, single, text) in
		[(Format::Cbor, 0xa2, 0xa1, 0x78), (Format::MsgPack, 0x82, 0x81, 0xd9)]
	{
		let mut key = vec![single; 9];
		key.push(1);
		key.extend([0; 9]);
		let fallback = format!("~key:{}", super::hex(&key));
		let mut bytes = vec![pair];
		bytes.extend(key);
		bytes.extend([1, text, fallback.len() as u8]);
		bytes.extend(fallback.as_bytes());
		bytes.push(2);
		let tree = clean(&bytes, format);
		let json = tree.to_json(NodeId::ROOT);
		for (name, value) in [(fallback.clone(), 1), (format!("~key:{fallback}"), 2)] {
			let id = tree.find(&[Seg::key(&name)]).unwrap();
			assert_eq!(tree.node(id).value, Value::Int(value));
			assert_eq!(json[&name], value);
		}
	}
}

#[test]
fn cbor_streams_and_bad_input() {
	let tree = clean(&h("01 6161 f6"), Format::Cbor);
	assert!(tree.stream);
	assert_eq!(tree.to_json(NodeId::ROOT), json!([1, "a", null]));
	assert_eq!(tree.node(tree.root().children[1]).span, 1..3);

	let cut = decode(&h("83 01 02"), Format::Cbor);
	assert_eq!(cut.errors.len(), 1);
	assert_eq!(cut.to_json(NodeId::ROOT), json!([1, 2]));
	assert_eq!(cut.root().span, 0..3);
	let cut = decode(&h("a2 6161 01 6162"), Format::Cbor);
	assert_eq!(cut.to_json(NodeId::ROOT), json!({"a": 1}));
	assert_eq!(cut.errors.len(), 1);
	for bad in
		["1c", "ff", "5b ffffffffffffffff 00", "9b ffffffffffffffff 01", "5f 61 00 ff", "f8 10", "3f"]
	{
		let tree = decode(&h(bad), Format::Cbor);
		assert_eq!(tree.errors.len(), 1, "{bad}: {:?}", tree.errors);
	}
	let deep = decode(&[vec![0x81; 1000], vec![0]].concat(), Format::Cbor);
	assert_eq!(deep.errors.len(), 1);
	let tags = decode(&[vec![0xc6; 1000], vec![0]].concat(), Format::Cbor);
	assert_eq!(tags.errors.len(), 1);
	let empty = decode(&[], Format::Cbor);
	assert!(empty.errors.is_empty() && empty.stream && empty.root().children.is_empty());
}

#[test]
fn msgpack_every_format() {
	let s = |s: &str| Value::Str(s.to_owned());
	let ts64 = {
		let v: u64 = (0x1dcd_6500_u64 << 34) | 0x514b_67b0;
		format!("d7ff{v:016x}")
	};
	let cases = [
		("05", Value::Int(5)),
		("7f", Value::Int(127)),
		("ff", Value::Int(-1)),
		("e0", Value::Int(-32)),
		("c0", Value::Null),
		("c2", Value::Bool(false)),
		("c3", Value::Bool(true)),
		("ccff", Value::Int(255)),
		("cd0100", Value::Int(256)),
		("ce00010000", Value::Int(65536)),
		("cf7fffffffffffffff", Value::Int(i64::MAX)),
		("cfffffffffffffffff", Value::Number("18446744073709551615".to_owned())),
		("d080", Value::Int(-128)),
		("d1ff00", Value::Int(-256)),
		("d2ffffffff", Value::Int(-1)),
		("d38000000000000000", Value::Int(i64::MIN)),
		("ca3fc00000", Value::Float(1.5)),
		("cb3ff8000000000000", Value::Float(1.5)),
		("a3616263", s("abc")),
		("d903616263", s("abc")),
		("da0003616263", s("abc")),
		("db00000003616263", s("abc")),
		("c4020102", Value::Bytes(vec![1, 2])),
		("c500020102", Value::Bytes(vec![1, 2])),
		("c6000000020102", Value::Bytes(vec![1, 2])),
		("d405aa", other("ext 5", "aa")),
		("d505aabb", other("ext 5", "aabb")),
		("d605aabbccdd", other("ext 5", "aabbccdd")),
		("d7050011223344556677", other("ext 5", "0011223344556677")),
		("d80500112233445566778899aabbccddeeff", other("ext 5", "00112233445566778899aabbccddeeff")),
		("c70307010203", other("ext 7", "010203")),
		("c8000107ff", other("ext 7", "ff")),
		("c900000001f9ff", other("ext -7", "ff")),
		("d6ff514b67b0", Value::Date("2013-03-21T20:04:00Z".to_owned())),
		(ts64.as_str(), Value::Date("2013-03-21T20:04:00.5Z".to_owned())),
		("c70cff00000000ffffffffffffffff", Value::Date("1969-12-31T23:59:59Z".to_owned())),
	];
	for (hex, value) in cases {
		let bytes = h(hex);
		let tree = clean(&bytes, Format::MsgPack);
		assert_eq!(tree.root().value, value, "{hex}");
		assert_eq!(tree.root().span, 0..bytes.len(), "{hex}");
	}
	let containers = [
		("93010203", json!([1, 2, 3])),
		("dc00020102", json!([1, 2])),
		("dd0000000101", json!([1])),
		("82a16101a1629202 03", json!({"a": 1, "b": [2, 3]})),
		("de0001a16101", json!({"a": 1})),
		("df00000001a161c0", json!({"a": null})),
		("8101 02", json!({"1": 2})),
		("81 920102 c3", json!({"[1, 2]": true})),
		("90", json!([])),
		("80", json!({})),
	];
	for (hex, expected) in containers {
		let tree = clean(&h(hex), Format::MsgPack);
		assert_eq!(tree.to_json(NodeId::ROOT), expected, "{hex}");
	}
	let tree = clean(&h("82a16101a162920203"), Format::MsgPack);
	let b = tree.node(tree.find(&[Seg::key("b")]).unwrap());
	assert_eq!(
		(b.key.as_ref().unwrap().span.clone(), b.entry.clone(), b.span.clone()),
		(4..6, 4..9, 6..9)
	);
}

#[test]
fn msgpack_streams_and_bad_input() {
	let tree = clean(&h("01 a161 c0"), Format::MsgPack);
	assert!(tree.stream);
	assert_eq!(tree.to_json(NodeId::ROOT), json!([1, "a", null]));
	let cut = decode(&h("92 01"), Format::MsgPack);
	assert_eq!(cut.errors.len(), 1);
	assert_eq!(cut.to_json(NodeId::ROOT), json!([1]));
	assert_eq!(cut.root().span, 0..2);
	let after = decode(&h("01 c1 02"), Format::MsgPack);
	assert_eq!(after.errors.len(), 1);
	assert_eq!(after.to_json(NodeId::ROOT), json!(1));
	for bad in ["dbffffffff00", "dfffffffff", "c7ff05", "cb3ff8", "82a161"] {
		let tree = decode(&h(bad), Format::MsgPack);
		assert_eq!(tree.errors.len(), 1, "{bad}");
	}
	let deep = decode(&[vec![0x91; 1000], vec![0]].concat(), Format::MsgPack);
	assert_eq!(deep.errors.len(), 1);
}

/// A BSON document of `(type, name, value bytes)` elements.
fn doc(elems: &[(u8, &str, Vec<u8>)]) -> Vec<u8> {
	let mut body = Vec::new();
	for (ty, name, value) in elems {
		body.push(*ty);
		body.extend_from_slice(name.as_bytes());
		body.push(0);
		body.extend_from_slice(value);
	}
	let mut out = ((body.len() + 5) as i32).to_le_bytes().to_vec();
	out.extend(body);
	out.push(0);
	out
}

fn bstr(s: &str) -> Vec<u8> {
	let mut out = ((s.len() + 1) as i32).to_le_bytes().to_vec();
	out.extend_from_slice(s.as_bytes());
	out.push(0);
	out
}

#[test]
fn bson_spec_examples() {
	let hello = b"\x16\x00\x00\x00\x02hello\x00\x06\x00\x00\x00world\x00\x00";
	let tree = clean(hello, Format::Bson);
	assert_eq!(tree.to_json(NodeId::ROOT), json!({"hello": "world"}));
	assert_eq!(tree.root().span, 0..22);
	let member = tree.node(tree.root().children[0]);
	assert_eq!(
		(member.key.as_ref().unwrap().span.clone(), member.entry.clone(), member.span.clone()),
		(5..10, 4..21, 11..21)
	);

	let awesome = b"\x31\x00\x00\x00\x04BSON\x00\x26\x00\x00\x00\x020\x00\x08\x00\x00\x00awesome\x00\x011\x00\x33\x33\x33\x33\x33\x33\x14\x40\x102\x00\xc2\x07\x00\x00\x00\x00";
	let tree = clean(awesome, Format::Bson);
	assert_eq!(tree.to_json(NodeId::ROOT), json!({"BSON": ["awesome", 5.05, 1986]}));
	let list = tree.node(tree.root().children[0]);
	assert!(matches!(list.value, Value::List));
	assert!(list.children.iter().all(|&c| tree.node(c).key.is_none()));

	let stream = clean(&[&hello[..], &hello[..]].concat(), Format::Bson);
	assert!(stream.stream);
	assert_eq!(stream.to_json(NodeId::ROOT), json!([{"hello": "world"}, {"hello": "world"}]));
	assert_eq!(stream.node(stream.root().children[1]).span, 22..44);
}

#[test]
fn bson_every_type() {
	let oid = h("507f1f77bcf86cd799439011");
	let uuid = h("00112233445566778899aabbccddeeff");
	let scope_code = {
		let code = bstr("x");
		let scope = doc(&[(0x10, "a", 1i32.to_le_bytes().to_vec())]);
		let mut v = ((4 + code.len() + scope.len()) as i32)
			.to_le_bytes()
			.to_vec();
		v.extend(code);
		v.extend(scope);
		v
	};
	let dec = |hi: u64, lo: u64| [lo.to_le_bytes(), hi.to_le_bytes()].concat();
	let bytes = doc(&[
		(0x01, "double", 1.5f64.to_le_bytes().to_vec()),
		(0x02, "string", bstr("hi")),
		(0x03, "doc", doc(&[(0x0a, "n", Vec::new())])),
		(0x04, "array", doc(&[(0x08, "0", vec![1])])),
		(0x05, "bin", [3i32.to_le_bytes().to_vec(), vec![0, 1, 2, 3]].concat()),
		(0x05, "uuid", [16i32.to_le_bytes().to_vec(), vec![4], uuid].concat()),
		(0x06, "undef", Vec::new()),
		(0x07, "oid", oid.clone()),
		(0x08, "bool", vec![0]),
		(0x09, "date", 1_363_896_240_500i64.to_le_bytes().to_vec()),
		(0x09, "before", (-1i64).to_le_bytes().to_vec()),
		(0x0a, "null", Vec::new()),
		(0x0b, "regex", b"a.*\0i\0".to_vec()),
		(0x0c, "dbptr", [bstr("db.c"), oid].concat()),
		(0x0d, "code", bstr("f()")),
		(0x0e, "symbol", bstr("sym")),
		(0x0f, "scoped", scope_code),
		(0x10, "int32", (-5i32).to_le_bytes().to_vec()),
		(0x11, "ts", ((10u64 << 32) | 3).to_le_bytes().to_vec()),
		(0x12, "int64", (1i64 << 40).to_le_bytes().to_vec()),
		(0x13, "dec", dec(0x3034_0000_0000_0000, 1234)),
		(0x7f, "max", Vec::new()),
		(0xff, "min", Vec::new()),
	]);
	let tree = clean(&bytes, Format::Bson);
	let get = |name: &str| {
		tree
			.node(tree.find(&[Seg::key(name)]).unwrap())
			.value
			.clone()
	};
	assert_eq!(get("double"), Value::Float(1.5));
	assert_eq!(get("string"), Value::Str("hi".to_owned()));
	assert_eq!(tree.to_json(tree.find(&[Seg::key("doc")]).unwrap()), json!({"n": null}));
	assert_eq!(tree.to_json(tree.find(&[Seg::key("array")]).unwrap()), json!([true]));
	assert_eq!(get("bin"), Value::Bytes(vec![1, 2, 3]));
	assert_eq!(get("uuid"), other("UUID", "00112233-4455-6677-8899-aabbccddeeff"));
	assert_eq!(get("undef"), other("undefined", "undefined"));
	assert_eq!(get("oid"), other("ObjectId", "507f1f77bcf86cd799439011"));
	assert_eq!(get("bool"), Value::Bool(false));
	assert_eq!(get("date"), Value::Date("2013-03-21T20:04:00.5Z".to_owned()));
	assert_eq!(get("before"), Value::Date("1969-12-31T23:59:59.999Z".to_owned()));
	assert_eq!(get("null"), Value::Null);
	assert_eq!(get("regex"), other("Regex", "/a.*/i"));
	assert_eq!(get("dbptr"), other("DBPointer", "db.c 507f1f77bcf86cd799439011"));
	assert_eq!(get("code"), other("JavaScript", "f()"));
	assert_eq!(get("symbol"), other("Symbol", "sym"));
	assert_eq!(get("scoped"), other("JavaScript with scope", "x"));
	assert_eq!(get("int32"), Value::Int(-5));
	assert_eq!(get("ts"), other("Timestamp", "Timestamp(10, 3)"));
	assert_eq!(get("int64"), Value::Int(1 << 40));
	assert_eq!(get("dec"), Value::Number("0.001234".to_owned()));
	assert_eq!(get("max"), other("MaxKey", "MaxKey"));
	assert_eq!(get("min"), other("MinKey", "MinKey"));
}

#[test]
fn bson_decimal128() {
	for (hi, lo, text) in [
		(0x3040_0000_0000_0000u64, 1u64, "1"),
		(0xb040_0000_0000_0000, 1, "-1"),
		(0xb040_0000_0000_0000, 0, "-0"),
		(0x3040_0000_0000_0000, 1234, "1234"),
		(0x3042_0000_0000_0000, 1234, "1.234E+4"),
		(0x3034_0000_0000_0000, 1234, "0.001234"),
		(0x3032_0000_0000_0000, 1, "1E-7"),
		(0x303e_0000_0000_0000, 12, "1.2"),
		(0x3040_0000_0000_0000, 0, "0"),
		(0x7c00_0000_0000_0000, 0, "NaN"),
		(0x7800_0000_0000_0000, 0, "Infinity"),
		(0xf800_0000_0000_0000, 0, "-Infinity"),
		(0x3046_0000_0000_0000, 0, "0E+3"),
	] {
		assert_eq!(decimal128(u128::from(hi) << 64 | u128::from(lo)), text, "{hi:x} {lo:x}");
	}
}

#[test]
fn bson_bad_input() {
	let two = doc(&[(0x10, "a", 1i32.to_le_bytes().to_vec()), (0x02, "b", bstr("long string"))]);
	let cut = decode(&two[..two.len() - 6], Format::Bson);
	assert_eq!(cut.errors.len(), 1);
	assert_eq!(cut.to_json(NodeId::ROOT), json!({"a": 1}));
	let unknown = decode(
		&doc(&[(0x10, "a", 1i32.to_le_bytes().to_vec()), (0x14, "x", Vec::new())]),
		Format::Bson,
	);
	assert_eq!(unknown.errors.len(), 1);
	assert_eq!(unknown.to_json(NodeId::ROOT), json!({"a": 1}));
	for bad in [
		doc(&[(0x02, "s", (-1i32).to_le_bytes().to_vec())]),
		doc(&[(0x02, "s", [i32::MAX.to_le_bytes().to_vec(), b"x\0".to_vec()].concat())]),
		doc(&[(0x08, "b", vec![2])]),
		doc(&[(0x05, "b", [i32::MAX.to_le_bytes().to_vec(), vec![0]].concat())]),
		b"\x04\x00\x00\x00".to_vec(),
		b"\x05\x00".to_vec(),
		b"\x06\x00\x00\x00\x00\x00".to_vec(),
	] {
		let tree = decode(&bad, Format::Bson);
		assert_eq!(tree.errors.len(), 1, "{bad:?}: {:?}", tree.errors);
	}
	// An empty binary value cut off before its subtype, by the end of the data
	// and by the end of its document.
	for bad in
		[b"\x64\x00\x00\x00\x05\x00\x00\x00\x00\x00".to_vec(), doc(&[(0x05, "b", vec![0; 4])])]
	{
		let tree = decode(&bad, Format::Bson);
		assert_eq!(tree.errors.len(), 1, "{bad:?}: {:?}", tree.errors);
		assert_eq!(tree.errors[0].message, "the data ends too early");
		assert_eq!(tree.to_json(NodeId::ROOT), json!({}), "no value is made up");
	}
	let mut deep = doc(&[]);
	for _ in 0..300 {
		deep = doc(&[(0x03, "d", deep)]);
	}
	assert_eq!(decode(&deep, Format::Bson).errors.len(), 1);
	let empty = decode(&[], Format::Bson);
	assert!(empty.errors.is_empty() && empty.stream);
}
