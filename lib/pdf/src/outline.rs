//! Document outlines (bookmarks), destinations, named destinations, and
//! `/PageLabels`.

use stencil_color::Rgba;
use stencil_hash::{HashMap, HashSet};
use stencil_math::Rect;

use crate::{
	object::{Dict, ObjRef, Object, decode_pdf_string},
	xref::XRef,
};

const MAX_OUTLINE_DEPTH: usize = 64;
const MAX_OUTLINE_NODES: usize = 65_536;
const MAX_TREE_DEPTH: usize = 64;
/// Above the Roman numeral range, use decimal for alphabetic labels too:
/// PDF repeats a single letter once per group of 26, even for a large `/St`.
const MAX_STYLED_PAGE_NUMBER: u32 = 3999;

/// How a PDF destination positions and scales the target page view (ISO 32000-1
/// §12.3.2.2).
#[derive(Clone, Debug, PartialEq)]
pub enum DestinationFit {
	/// `/XYZ left top zoom` — position `(left, top)` at the top-left with
	/// optional zoom factor.
	Xyz {
		/// Optional horizontal coordinate in page space.
		left: Option<f32>,
		/// Optional vertical coordinate in page space.
		top:  Option<f32>,
		/// Optional zoom factor.
		zoom: Option<f32>,
	},
	/// `/Fit` — fit the entire page within the viewport.
	Fit,
	/// `/FitH top` — fit page width with vertical coordinate `top` at the top
	/// edge.
	FitH {
		/// Optional vertical coordinate in page space.
		top: Option<f32>,
	},
	/// `/FitV left` — fit page height with horizontal coordinate `left` at the
	/// left edge.
	FitV {
		/// Optional horizontal coordinate in page space.
		left: Option<f32>,
	},
	/// `/FitR left bottom right top` — fit the specified page rectangle.
	FitR(Rect),
	/// `/FitB` — fit the page's bounding box within the viewport.
	FitB,
	/// `/FitBH top` — fit bounding box width with `top` at the top edge.
	FitBH {
		/// Optional vertical coordinate in page space.
		top: Option<f32>,
	},
	/// `/FitBV left` — fit bounding box height with `left` at the left edge.
	FitBV {
		/// Optional horizontal coordinate in page space.
		left: Option<f32>,
	},
}

/// A resolved or named PDF destination.
#[derive(Clone, Debug, PartialEq)]
pub struct Destination {
	/// Target 0-based page index, if resolved.
	pub page_index: Option<usize>,
	/// Named destination key if the destination originated from a name/string.
	pub named:      Option<String>,
	/// Viewport fit specification.
	pub fit:        DestinationFit,
}

/// A node in the document's outline (bookmark) tree.
#[derive(Clone, Debug, PartialEq)]
pub struct OutlineItem {
	/// Display title of the bookmark.
	pub title:  String,
	/// Whether the title should be rendered bold (`/F` bit 2).
	pub bold:   bool,
	/// Whether the title should be rendered italic (`/F` bit 1).
	pub italic: bool,
	/// Optional display color (`/C`).
	pub color:  Option<Rgba>,
	/// Optional in-document destination.
	pub dest:   Option<Destination>,
	/// Optional external URI target (`/A` with `/S /URI`).
	pub url:    Option<String>,
	/// Nested child outline items.
	pub items:  Vec<Self>,
}

/// Parses a PDF destination object (explicit array, dictionary with `/D`, or
/// named destination).
///
/// Returns `None` when `/D` dictionaries form a cycle or nest deeper than
/// [`MAX_TREE_DEPTH`].
pub(crate) fn parse_destination(
	obj: &Object,
	xref: &XRef,
	page_refs: &HashMap<ObjRef, usize>,
	named_dests: Option<&HashMap<String, Destination>>,
) -> Option<Destination> {
	let mut resolved = xref.resolve(obj).ok()?;
	for depth in 0..=MAX_TREE_DEPTH {
		let inner = match resolved.as_ref() {
			Object::Name(name) => return Some(resolve_named_dest(name.as_ref(), named_dests)),
			Object::String(bytes) => {
				let key = decode_pdf_string(bytes);
				return Some(resolve_named_dest(&key, named_dests));
			},
			Object::Array(arr) => return parse_explicit_dest_array(arr, xref, page_refs),
			Object::Dict(dict) if depth < MAX_TREE_DEPTH => xref.resolve(dict.get("D")?).ok()?,
			_ => return None,
		};
		resolved = inner;
	}
	None
}

fn resolve_named_dest(
	name: &str,
	named_dests: Option<&HashMap<String, Destination>>,
) -> Destination {
	if let Some(map) = named_dests
		&& let Some(found) = map.get(name)
	{
		let mut dest = found.clone();
		dest.named = Some(name.to_owned());
		return dest;
	}
	Destination {
		page_index: None,
		named:      Some(name.to_owned()),
		fit:        DestinationFit::Fit,
	}
}

fn parse_explicit_dest_array(
	arr: &[Object],
	xref: &XRef,
	page_refs: &HashMap<ObjRef, usize>,
) -> Option<Destination> {
	if arr.is_empty() {
		return None;
	}
	let page_index = match &arr[0] {
		Object::Reference(r) => page_refs.get(r).copied(),
		Object::Int(i) if *i >= 0 => Some(*i as usize),
		_ => None,
	};

	let fit_name = arr
		.get(1)
		.and_then(|o| xref.resolve(o).ok())
		.and_then(|o| o.as_name().map(str::to_owned));

	let num = |idx: usize| -> Option<f32> {
		let obj = arr.get(idx)?;
		let resolved = xref.resolve(obj).ok()?;
		resolved.as_f32()
	};

	let fit = match fit_name.as_deref() {
		Some("XYZ") => DestinationFit::Xyz { left: num(2), top: num(3), zoom: num(4) },
		Some("FitH") => DestinationFit::FitH { top: num(2) },
		Some("FitV") => DestinationFit::FitV { left: num(2) },
		Some("FitR") => {
			let x0 = num(2).unwrap_or(0.0);
			let y0 = num(3).unwrap_or(0.0);
			let x1 = num(4).unwrap_or(x0);
			let y1 = num(5).unwrap_or(y0);
			let min_x = x0.min(x1);
			let min_y = y0.min(y1);
			DestinationFit::FitR(Rect::new(min_x, min_y, x0.max(x1) - min_x, y0.max(y1) - min_y))
		},
		Some("FitB") => DestinationFit::FitB,
		Some("FitBH") => DestinationFit::FitBH { top: num(2) },
		Some("FitBV") => DestinationFit::FitBV { left: num(2) },
		_ => DestinationFit::Fit,
	};

	Some(Destination { page_index, named: None, fit })
}

/// Parses all named destinations from the catalog (`/Dests` dictionary and
/// `/Names -> /Dests` tree).
pub(crate) fn parse_named_destinations(
	catalog: &Dict,
	xref: &XRef,
	page_refs: &HashMap<ObjRef, usize>,
) -> HashMap<String, Destination> {
	let mut out = HashMap::default();

	// PDF 1.1 catalog /Dests dictionary.
	if let Some(dests_obj) = catalog.get("Dests")
		&& let Ok(Some(dests_dict)) = xref.resolve_dict(dests_obj)
	{
		for (k, v) in dests_dict.iter() {
			if let Some(mut dest) = parse_destination(v, xref, page_refs, None) {
				dest.named = Some(k.to_owned());
				out.insert(k.to_owned(), dest);
			}
		}
	}

	// PDF 1.2+ catalog /Names -> /Dests name tree.
	if let Some(names_obj) = catalog.get("Names")
		&& let Ok(Some(names_dict)) = xref.resolve_dict(names_obj)
		&& let Some(dests_tree) = names_dict.get("Dests")
	{
		let mut visited = HashSet::default();
		walk_name_tree(dests_tree, xref, &mut visited, 0, &mut |key, val| {
			if let Some(mut dest) = parse_destination(val, xref, page_refs, None) {
				dest.named = Some(key.clone());
				out.insert(key, dest);
			}
		});
	}

	out
}

fn walk_name_tree(
	node_obj: &Object,
	xref: &XRef,
	visited: &mut HashSet<ObjRef>,
	depth: usize,
	visit: &mut impl FnMut(String, &Object),
) {
	if depth >= MAX_TREE_DEPTH {
		return;
	}
	if let Some(r) = node_obj.as_ref()
		&& !visited.insert(r)
	{
		return;
	}
	let Ok(Some(dict)) = xref.resolve_dict(node_obj) else {
		return;
	};

	if let Some(names_obj) = dict.get("Names")
		&& let Ok(Some(arr)) = xref.resolve_array(names_obj)
	{
		for pair in arr.as_chunks::<2>().0 {
			let key = match xref.resolve(&pair[0]).ok().as_deref() {
				Some(Object::String(bytes)) => decode_pdf_string(bytes),
				Some(Object::Name(n)) => n.to_string(),
				_ => continue,
			};
			visit(key, &pair[1]);
		}
	}

	if let Some(kids_obj) = dict.get("Kids")
		&& let Ok(Some(kids)) = xref.resolve_array(kids_obj)
	{
		for kid in &kids {
			walk_name_tree(kid, xref, visited, depth + 1, visit);
		}
	}
}

/// Parses the document outline tree from the catalog `/Outlines` entry.
pub(crate) fn parse_outline(
	catalog: &Dict,
	xref: &XRef,
	page_refs: &HashMap<ObjRef, usize>,
	named_dests: &HashMap<String, Destination>,
) -> Vec<OutlineItem> {
	let Some(outlines_obj) = catalog.get("Outlines") else {
		return Vec::new();
	};
	let Ok(Some(root)) = xref.resolve_dict(outlines_obj) else {
		return Vec::new();
	};
	let Some(first) = root.get("First") else {
		return Vec::new();
	};

	let mut visited = HashSet::default();
	let mut count = 0usize;
	parse_outline_siblings(first, xref, page_refs, named_dests, &mut visited, &mut count, 0)
}

fn parse_outline_siblings(
	first_obj: &Object,
	xref: &XRef,
	page_refs: &HashMap<ObjRef, usize>,
	named_dests: &HashMap<String, Destination>,
	visited: &mut HashSet<ObjRef>,
	count: &mut usize,
	depth: usize,
) -> Vec<OutlineItem> {
	if depth >= MAX_OUTLINE_DEPTH {
		return Vec::new();
	}

	let mut items = Vec::new();
	let mut current = Some(first_obj.clone());

	while let Some(obj) = current {
		if *count >= MAX_OUTLINE_NODES {
			break;
		}
		if let Some(r) = obj.as_ref()
			&& !visited.insert(r)
		{
			break;
		}
		let Ok(Some(dict)) = xref.resolve_dict(&obj) else {
			break;
		};
		*count += 1;

		let title = dict
			.get("Title")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| o.as_bytes().map(decode_pdf_string))
			.unwrap_or_default();

		let flags = dict.get_i64("F").unwrap_or(0);
		let italic = (flags & 1) != 0;
		let bold = (flags & 2) != 0;

		let color = dict
			.get("C")
			.and_then(|o| xref.resolve_array(o).ok().flatten())
			.and_then(|arr| {
				if arr.len() >= 3 {
					let r = arr[0].as_f32()?.clamp(0.0, 1.0);
					let g = arr[1].as_f32()?.clamp(0.0, 1.0);
					let b = arr[2].as_f32()?.clamp(0.0, 1.0);
					Some(Rgba::new(r, g, b, 1.0))
				} else {
					None
				}
			});

		let mut dest = dict
			.get("Dest")
			.and_then(|o| parse_destination(o, xref, page_refs, Some(named_dests)));
		let mut url = None;

		if dest.is_none()
			&& let Some(action_obj) = dict.get("A")
			&& let Ok(Some(action_dict)) = xref.resolve_dict(action_obj)
		{
			match action_dict.get_name("S") {
				Some("GoTo") => {
					if let Some(d) = action_dict.get("D") {
						dest = parse_destination(d, xref, page_refs, Some(named_dests));
					}
				},
				Some("URI") => {
					if let Some(uri_obj) = action_dict.get("URI")
						&& let Ok(resolved) = xref.resolve(uri_obj)
						&& let Some(bytes) = resolved.as_bytes()
					{
						url = Some(decode_pdf_string(bytes));
					}
				},
				_ => {},
			}
		}

		let children = dict.get("First").map_or_default(|child_first| {
			parse_outline_siblings(
				child_first,
				xref,
				page_refs,
				named_dests,
				visited,
				count,
				depth + 1,
			)
		});

		items.push(OutlineItem { title, bold, italic, color, dest, url, items: children });

		current = dict.get("Next").cloned();
	}

	items
}

#[derive(Clone, Copy, Debug)]
enum PageLabelStyle {
	Decimal,
	UpperRoman,
	LowerRoman,
	UpperAlpha,
	LowerAlpha,
	None,
}

#[derive(Clone, Debug)]
struct PageLabelRange {
	start_page: usize,
	style:      PageLabelStyle,
	prefix:     String,
	start_num:  u32,
}

/// Parses `/PageLabels` number tree from the catalog into a per-page label
/// list.
pub(crate) fn parse_page_labels(
	catalog: &Dict,
	xref: &XRef,
	num_pages: usize,
) -> Option<Vec<String>> {
	if num_pages == 0 {
		return None;
	}
	let labels_obj = catalog.get("PageLabels")?;
	let mut ranges = Vec::new();
	let mut visited = HashSet::default();
	walk_number_tree(labels_obj, xref, &mut visited, 0, &mut |page_idx, val| {
		let Ok(Some(dict)) = xref.resolve_dict(val) else {
			return;
		};
		let style = match dict.get_name("S") {
			Some("D") => PageLabelStyle::Decimal,
			Some("R") => PageLabelStyle::UpperRoman,
			Some("r") => PageLabelStyle::LowerRoman,
			Some("A") => PageLabelStyle::UpperAlpha,
			Some("a") => PageLabelStyle::LowerAlpha,
			_ => PageLabelStyle::None,
		};
		let prefix = dict
			.get("P")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| o.as_bytes().map(decode_pdf_string))
			.unwrap_or_default();
		let start_num = dict
			.get_i64("St")
			.and_then(|v| u32::try_from(v).ok())
			.unwrap_or(1)
			.max(1);
		ranges.push(PageLabelRange { start_page: page_idx, style, prefix, start_num });
	});

	if ranges.is_empty() {
		return None;
	}
	ranges.sort_by_key(|r| r.start_page);

	let mut labels = Vec::with_capacity(num_pages);
	let mut range_idx = 0usize;
	for page in 0..num_pages {
		while range_idx + 1 < ranges.len() && ranges[range_idx + 1].start_page <= page {
			range_idx += 1;
		}
		if page < ranges[0].start_page {
			labels.push((page + 1).to_string());
			continue;
		}
		let r = &ranges[range_idx];
		let offset = (page - r.start_page) as u32;
		let n = r.start_num.saturating_add(offset);
		let mut label = r.prefix.clone();
		match r.style {
			PageLabelStyle::Decimal => label.push_str(&n.to_string()),
			PageLabelStyle::UpperRoman => label.push_str(&to_roman(n, true)),
			PageLabelStyle::LowerRoman => label.push_str(&to_roman(n, false)),
			PageLabelStyle::UpperAlpha => label.push_str(&to_alpha(n, true)),
			PageLabelStyle::LowerAlpha => label.push_str(&to_alpha(n, false)),
			PageLabelStyle::None => {},
		}
		labels.push(label);
	}
	Some(labels)
}

fn walk_number_tree(
	node_obj: &Object,
	xref: &XRef,
	visited: &mut HashSet<ObjRef>,
	depth: usize,
	visit: &mut impl FnMut(usize, &Object),
) {
	if depth >= MAX_TREE_DEPTH {
		return;
	}
	if let Some(r) = node_obj.as_ref()
		&& !visited.insert(r)
	{
		return;
	}
	let Ok(Some(dict)) = xref.resolve_dict(node_obj) else {
		return;
	};

	if let Some(nums_obj) = dict.get("Nums")
		&& let Ok(Some(arr)) = xref.resolve_array(nums_obj)
	{
		for pair in arr.as_chunks::<2>().0 {
			if let Ok(resolved_key) = xref.resolve(&pair[0])
				&& let Some(idx) = resolved_key.as_i64()
				&& idx >= 0
			{
				visit(idx as usize, &pair[1]);
			}
		}
	}

	if let Some(kids_obj) = dict.get("Kids")
		&& let Ok(Some(kids)) = xref.resolve_array(kids_obj)
	{
		for kid in &kids {
			walk_number_tree(kid, xref, visited, depth + 1, visit);
		}
	}
}

fn to_roman(mut n: u32, upper: bool) -> String {
	if n == 0 || n > MAX_STYLED_PAGE_NUMBER {
		return n.to_string();
	}
	const TABLE: &[(u32, &str)] = &[
		(1000, "M"),
		(900, "CM"),
		(500, "D"),
		(400, "CD"),
		(100, "C"),
		(90, "XC"),
		(50, "L"),
		(40, "XL"),
		(10, "X"),
		(9, "IX"),
		(5, "V"),
		(4, "IV"),
		(1, "I"),
	];
	let mut out = String::new();
	for &(val, sym) in TABLE {
		while n >= val {
			out.push_str(sym);
			n -= val;
		}
	}
	if upper { out } else { out.to_ascii_lowercase() }
}

fn to_alpha(n: u32, upper: bool) -> String {
	if n == 0 {
		return String::new();
	}
	if n > MAX_STYLED_PAGE_NUMBER {
		return n.to_string();
	}
	let zero_based = n - 1;
	let count = (zero_based / 26) as usize + 1;
	let letter = (if upper { b'A' } else { b'a' } + (zero_based % 26) as u8) as char;
	std::iter::repeat_n(letter, count).collect()
}
