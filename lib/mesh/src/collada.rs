//! Collada 1.4 / 1.5 (`.dae`) XML 3D scene parser: `<asset>` up-axis and unit
//! scaling, `<library_images>`, `<library_effects>` (`phong`, `blinn`,
//! `lambert`, `constant`), `<library_materials>`, `<library_geometries>`
//! (`<triangles>`, `<polylist>`, `<polygons>`, `<trifans>`, `<tristrips>`,
//! `<lines>`, `<linestrips>`), `<library_controllers>` rest-pose skin/morph
//! references, `<library_cameras>`, `<library_nodes>`, and
//! `<library_visual_scenes>` hierarchical transforms and instancing.

use std::{rc::Rc, sync::Arc};

use stencil_color::Rgba8;
use stencil_encoding::{
	data_url::{DataUrl, strip_scheme},
	percent,
};
use stencil_hash::HashMap;
use stencil_math::{DMat3, DMat4, DVec3, DVec4, Vec2, Vec3};
use stencil_xml::{Document, Error as XmlError, Node as XmlNode, ParsingOptions};

use crate::{
	AlphaMode, Channel, Error, Files, Input, Lookup, Map, MapSource, Material, Mesh, Primitive,
	Viewpoint, Wrap,
	mesh::{Filter, Groups, Sampling},
	polygon::Triangulator,
	resolve,
};

/// Maximum `<node>` / `<instance_node>` recursion depth.
const MAX_NODE_DEPTH: usize = 64;
/// Maximum total scene-node / instance visits (guards against DAG bombs).
const MAX_VISITS: usize = 65_536;
/// Maximum output vertices accepted before skipping further instances.
const MAX_VERTICES: usize = 1 << 24;
/// Maximum floats parsed from a single `<float_array>`.
const MAX_FLOATS: usize = 1 << 24;
/// Sentinel index for an absent vertex attribute in deduplication keys.
const NONE: u32 = u32::MAX;
/// Opaque white vertex color for vertices lacking a `COLOR` attribute.
const WHITE: Rgba8 = Rgba8::new(255, 255, 255, 255);

/// Turns Collada `Z_UP` (`+X` right, `+Z` up, `-Y` out) to `Y_UP` (`+X` right,
/// `+Y` up, `+Z` out): `(x, y, z) -> (x, z, -y)`.
const Z_UP_TO_Y_UP: DMat4 = DMat4::from_cols(DVec4::X, DVec4::NEG_Z, DVec4::Y, DVec4::W);

/// Turns Collada `X_UP` (`-Y` right, `+X` up, `+Z` out) to `Y_UP` (`+X` right,
/// `+Y` up, `+Z` out): `(x, y, z) -> (-y, x, z)`.
const X_UP_TO_Y_UP: DMat4 = DMat4::from_cols(DVec4::Y, DVec4::NEG_X, DVec4::Z, DVec4::W);

/// Parses Collada XML `bytes` into a [`Mesh`], resolving external texture
/// images against `files` and listing unknown local paths in
/// [`Mesh::requires`].
pub fn parse(bytes: &[u8], input: Input, files: &Files) -> Result<Mesh, Error> {
	let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
	if bytes.is_empty() {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Empty)
		};
	}
	let Ok(text) = std::str::from_utf8(bytes) else {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Malformed("invalid UTF-8 in Collada document".to_owned()))
		};
	};
	let options = ParsingOptions {
		allow_dtd:              false,
		allow_unbound_prefixes: true,
		nodes_limit:            2_000_000,
	};
	let doc = match Document::parse_with_options(text, options) {
		Ok(doc) => doc,
		Err(_) if input == Input::Partial => return Ok(Mesh::default()),
		Err(XmlError::UnexpectedEof(_) | XmlError::UnclosedTag(_)) => return Err(Error::Truncated),
		Err(err) => return Err(Error::Malformed(err.to_string())),
	};
	let root = doc.root_element();
	if !root.has_tag_name("COLLADA") {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Malformed(format!(
				"expected <COLLADA> root element, found <{}>",
				root.tag_name().name()
			)))
		};
	}

	let index = DocIndex::build(root);
	let mut builder = Builder::new(&index, files);
	builder.run();
	Ok(builder.finish())
}

/// Strips a leading `#` fragment marker from a Collada URI reference.
fn strip_hash(s: &str) -> &str {
	let s = s.trim();
	s.strip_prefix('#').unwrap_or(s)
}

/// Finds the first direct child element of `node` with local name `tag`.
fn child_tag<'a, 'input>(node: XmlNode<'a, 'input>, tag: &str) -> Option<XmlNode<'a, 'input>> {
	node.children().find(|n| n.has_tag_name(tag))
}

/// Iterates over direct child elements of `node` with local name `tag`.
fn children_tag<'a, 'input>(
	node: XmlNode<'a, 'input>,
	tag: &'static str,
) -> impl Iterator<Item = XmlNode<'a, 'input>> + use<'a, 'input> {
	node.children().filter(move |n| n.has_tag_name(tag))
}

/// Parses whitespace-separated `f32` values from `text`, capped at `limit`.
fn parse_f32s(text: &str, hint: usize, limit: usize) -> Vec<f32> {
	let cap = hint.min(text.len() / 2 + 1).min(limit);
	let mut out = Vec::with_capacity(cap);
	for tok in text.split_ascii_whitespace() {
		if out.len() >= limit {
			break;
		}
		if let Ok(v) = tok.parse::<f32>() {
			out.push(v);
		}
	}
	out
}

/// Parses up to `N` whitespace-separated `f64` values from `text`.
fn parse_f64_exact<const N: usize>(text: &str) -> Option<[f64; N]> {
	let mut out = [0.0_f64; N];
	let mut it = text.split_ascii_whitespace();
	for slot in &mut out {
		let v = it.next()?.parse::<f64>().ok()?;
		if !v.is_finite() {
			return None;
		}
		*slot = v;
	}
	Some(out)
}

/// Parses up to `N` whitespace-separated `f32` values from `text`.
fn parse_f32_color(text: &str) -> Option<[f32; 4]> {
	let mut it = text.split_ascii_whitespace();
	let r = it.next()?.parse::<f32>().ok()?;
	let g = it.next()?.parse::<f32>().ok()?;
	let b = it.next()?.parse::<f32>().ok()?;
	let a = it.next().and_then(|s| s.parse::<f32>().ok()).unwrap_or(1.0);
	if [r, g, b, a].iter().all(|v| v.is_finite()) {
		Some([r, g, b, a])
	} else {
		None
	}
}

/// Parses whitespace-separated signed integers from `text`.
fn parse_ints(text: &str) -> Vec<i64> {
	let mut out = Vec::new();
	for tok in text.split_ascii_whitespace() {
		if let Ok(v) = tok.parse::<i64>() {
			out.push(v);
		}
	}
	out
}

/// Parses whitespace-separated non-negative counts (`<vcount>`).
fn parse_counts(text: &str) -> Vec<usize> {
	let mut out = Vec::new();
	for tok in text.split_ascii_whitespace() {
		if let Ok(v) = tok.parse::<usize>() {
			out.push(v);
		}
	}
	out
}

/// Parses a Collada `<image>` element's relative file path or URI.
///
/// Supports both Collada 1.4 (`<init_from>path</init_from>`) and Collada 1.5
/// (`<init_from><ref>path</ref></init_from>`).
fn read_image_path(image: XmlNode<'_, '_>) -> Option<String> {
	let init = child_tag(image, "init_from")?;
	let raw = if let Some(ref_node) = child_tag(init, "ref") {
		ref_node.child_text()
	} else {
		init.child_text()
	};
	let trimmed = raw.trim();
	if trimmed.is_empty() {
		None
	} else {
		Some(trimmed.to_owned())
	}
}

/// Asset-level transform: up-axis rotation times meter unit scale.
fn read_asset_transform(root: XmlNode<'_, '_>) -> DMat4 {
	let Some(asset) = child_tag(root, "asset") else {
		return DMat4::IDENTITY;
	};
	let up = child_tag(asset, "up_axis")
		.map(|n| n.child_text())
		.map_or(DMat4::IDENTITY, |txt| match txt.trim() {
			"Z_UP" => Z_UP_TO_Y_UP,
			"X_UP" => X_UP_TO_Y_UP,
			_ => DMat4::IDENTITY,
		});
	let meter = child_tag(asset, "unit")
		.and_then(|n| n.attribute("meter"))
		.and_then(|s| s.trim().parse::<f64>().ok())
		.filter(|&m| m.is_finite() && m > 0.0)
		.unwrap_or(1.0);
	if (meter - 1.0).abs() < 1e-12 {
		up
	} else {
		up * DMat4::from_diagonal(DVec4::new(meter, meter, meter, 1.0))
	}
}

/// A parsed Collada `<sampler2D>` parameter.
#[derive(Clone, Debug)]
struct SamplerDef<'a> {
	/// Collada 1.4 `<source>` (references a `<surface>` `sid`, or directly an
	/// image `id`).
	source:         Option<String>,
	/// Collada 1.5 `<instance_image url="#..."/>` (references an image `id`).
	instance_image: Option<&'a str>,
	/// Wrap modes along `S` and `T`.
	wrap:           [Wrap; 2],
	/// Texture filter modes.
	filter:         Filter,
}

/// Shader model in `<profile_COMMON><technique>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShaderKind {
	Phong,
	Blinn,
	Lambert,
	Constant,
}

/// Transparency interpretation on `<transparent opaque="...">`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpaqueMode {
	AOne,
	AZero,
	RgbZero,
	RgbOne,
}

/// A Collada `common_color_or_texture_type` value.
#[derive(Clone, Debug)]
enum ColorOrTex<'a> {
	/// Direct RGBA color.
	Color([f32; 4]),
	/// Reference to a sampler (or image) and a `texcoord` semantic symbol.
	Texture {
		/// `texture="..."` attribute (sampler `sid` or image `id`).
		texture:  &'a str,
		/// `texcoord="..."` attribute (semantic bound in `<instance_material>`).
		texcoord: Option<&'a str>,
	},
}

/// A parsed `<effect>` from `<library_effects>`.
struct EffectDef<'a> {
	/// Local `<image>` definitions inside `<effect>` or `<profile_COMMON>`.
	local_images: HashMap<&'a str, String>,
	/// `<newparam sid="..."><surface><init_from>img_id</init_from></surface>`.
	surfaces:     HashMap<&'a str, String>,
	/// `<newparam sid="..."><sampler2D>...</sampler2D>`.
	samplers:     HashMap<&'a str, SamplerDef<'a>>,
	/// Shader model.
	shader:       ShaderKind,
	/// `<diffuse>` channel.
	diffuse:      Option<ColorOrTex<'a>>,
	/// `<specular>` channel.
	specular:     Option<ColorOrTex<'a>>,
	/// `<emission>` channel.
	emission:     Option<ColorOrTex<'a>>,
	/// `<transparent opaque="...">` channel.
	transparent:  Option<(OpaqueMode, ColorOrTex<'a>)>,
	/// `<transparency><float>` scalar.
	transparency: Option<f32>,
	/// `<shininess><float>` exponent.
	shininess:    Option<f32>,
	/// Extension `<bump><texture .../>` if present.
	bump:         Option<ColorOrTex<'a>>,
}

/// A parsed `<material>` from `<library_materials>`.
struct MaterialDef<'a> {
	/// Human-readable name (falls back to `id`).
	name:      String,
	/// Target effect `id` (without `#`).
	effect_id: Option<&'a str>,
}

/// A parsed `<controller>` (`<skin>` or `<morph>`) from
/// `<library_controllers>`.
struct ControllerDef<'a> {
	/// Target geometry `id` (without `#`).
	geometry_id:       &'a str,
	/// Optional `<bind_shape_matrix>` (identity for `<morph>` or when absent).
	bind_shape_matrix: DMat4,
}

/// A parsed `<camera>` from `<library_cameras>`.
#[derive(Clone, Copy, Debug)]
struct CameraDef {
	/// Perspective vertical field of view in radians, when perspective.
	fov_y: Option<f32>,
	/// Orthographic half-height, when orthographic.
	ortho: Option<f32>,
}

/// Top-level index of all Collada libraries in the XML document.
struct DocIndex<'a, 'input> {
	asset_transform:    DMat4,
	images:             HashMap<&'a str, String>,
	effects:            HashMap<&'a str, EffectDef<'a>>,
	materials:          HashMap<&'a str, MaterialDef<'a>>,
	geometries:         HashMap<&'a str, XmlNode<'a, 'input>>,
	geometry_order:     Vec<&'a str>,
	controllers:        HashMap<&'a str, ControllerDef<'a>>,
	cameras:            HashMap<&'a str, CameraDef>,
	visual_scenes:      HashMap<&'a str, XmlNode<'a, 'input>>,
	first_visual_scene: Option<XmlNode<'a, 'input>>,
	nodes_by_id:        HashMap<&'a str, XmlNode<'a, 'input>>,
	scene_url:          Option<&'a str>,
}

impl<'a, 'input> DocIndex<'a, 'input> {
	/// Indexes all Collada libraries under `<COLLADA>` `root`.
	fn build(root: XmlNode<'a, 'input>) -> Self {
		let mut index = Self {
			asset_transform:    read_asset_transform(root),
			images:             HashMap::default(),
			effects:            HashMap::default(),
			materials:          HashMap::default(),
			geometries:         HashMap::default(),
			geometry_order:     Vec::new(),
			controllers:        HashMap::default(),
			cameras:            HashMap::default(),
			visual_scenes:      HashMap::default(),
			first_visual_scene: None,
			nodes_by_id:        HashMap::default(),
			scene_url:          None,
		};
		for child in root.children() {
			if !child.is_element() {
				continue;
			}
			match child.tag_name().name() {
				"library_images" => index.read_library_images(child),
				"library_effects" => index.read_library_effects(child),
				"library_materials" => index.read_library_materials(child),
				"library_geometries" => index.read_library_geometries(child),
				"library_controllers" => index.read_library_controllers(child),
				"library_cameras" => index.read_library_cameras(child),
				"library_nodes" => index.index_nodes_recursive(child, 0),
				"library_visual_scenes" => index.read_library_visual_scenes(child),
				"scene" => {
					if let Some(inst) = child_tag(child, "instance_visual_scene")
						&& let Some(url) = inst.attribute("url")
					{
						index.scene_url = Some(strip_hash(url));
					}
				},
				_ => {},
			}
		}
		index
	}

	fn read_library_images(&mut self, lib: XmlNode<'a, 'input>) {
		for img in children_tag(lib, "image") {
			if let Some(id) = img.attribute("id")
				&& let Some(path) = read_image_path(img)
			{
				self.images.insert(id, path);
			}
		}
	}

	fn read_library_effects(&mut self, lib: XmlNode<'a, 'input>) {
		for eff in children_tag(lib, "effect") {
			if let Some(id) = eff.attribute("id")
				&& let Some(parsed) = parse_effect(eff)
			{
				self.effects.insert(id, parsed);
			}
		}
	}

	fn read_library_materials(&mut self, lib: XmlNode<'a, 'input>) {
		for mat in children_tag(lib, "material") {
			let Some(id) = mat.attribute("id") else {
				continue;
			};
			let name = mat.attribute("name").unwrap_or(id).to_owned();
			let effect_id = child_tag(mat, "instance_effect")
				.and_then(|n| n.attribute("url"))
				.map(strip_hash);
			self.materials.insert(id, MaterialDef { name, effect_id });
		}
	}

	fn read_library_geometries(&mut self, lib: XmlNode<'a, 'input>) {
		for geom in children_tag(lib, "geometry") {
			if let Some(id) = geom.attribute("id") {
				self.geometries.insert(id, geom);
				self.geometry_order.push(id);
			}
		}
	}

	fn read_library_controllers(&mut self, lib: XmlNode<'a, 'input>) {
		for ctrl in children_tag(lib, "controller") {
			let Some(id) = ctrl.attribute("id") else {
				continue;
			};
			if let Some(skin) = child_tag(ctrl, "skin")
				&& let Some(src) = skin.attribute("source")
			{
				let bind_shape_matrix = child_tag(skin, "bind_shape_matrix")
					.and_then(|n| parse_row_major_matrix(&n.child_text()))
					.unwrap_or(DMat4::IDENTITY);
				self
					.controllers
					.insert(id, ControllerDef { geometry_id: strip_hash(src), bind_shape_matrix });
			} else if let Some(morph) = child_tag(ctrl, "morph")
				&& let Some(src) = morph.attribute("source")
			{
				self.controllers.insert(id, ControllerDef {
					geometry_id:       strip_hash(src),
					bind_shape_matrix: DMat4::IDENTITY,
				});
			}
		}
	}

	fn read_library_cameras(&mut self, lib: XmlNode<'a, 'input>) {
		for cam in children_tag(lib, "camera") {
			let Some(id) = cam.attribute("id") else {
				continue;
			};
			let Some(optics) = child_tag(cam, "optics") else {
				continue;
			};
			let Some(common) = child_tag(optics, "technique_common") else {
				continue;
			};
			if let Some(persp) = child_tag(common, "perspective") {
				let yfov = child_tag(persp, "yfov")
					.and_then(|n| n.child_text().trim().parse::<f32>().ok())
					.filter(|v| v.is_finite() && *v > 0.0 && *v < 180.0);
				let xfov = child_tag(persp, "xfov")
					.and_then(|n| n.child_text().trim().parse::<f32>().ok())
					.filter(|v| v.is_finite() && *v > 0.0 && *v < 180.0);
				let fov_deg = yfov.or(xfov).unwrap_or(45.0);
				self
					.cameras
					.insert(id, CameraDef { fov_y: Some(fov_deg.to_radians()), ortho: None });
			} else if let Some(ortho) = child_tag(common, "orthographic") {
				let ymag = child_tag(ortho, "ymag")
					.and_then(|n| n.child_text().trim().parse::<f32>().ok())
					.filter(|v| v.is_finite() && *v > 0.0);
				let xmag = child_tag(ortho, "xmag")
					.and_then(|n| n.child_text().trim().parse::<f32>().ok())
					.filter(|v| v.is_finite() && *v > 0.0);
				let mag = ymag.or(xmag).unwrap_or(1.0);
				self
					.cameras
					.insert(id, CameraDef { fov_y: None, ortho: Some(mag) });
			}
		}
	}

	fn read_library_visual_scenes(&mut self, lib: XmlNode<'a, 'input>) {
		for scene in children_tag(lib, "visual_scene") {
			if self.first_visual_scene.is_none() {
				self.first_visual_scene = Some(scene);
			}
			if let Some(id) = scene.attribute("id") {
				self.visual_scenes.insert(id, scene);
			}
			self.index_nodes_recursive(scene, 0);
		}
	}

	fn index_nodes_recursive(&mut self, parent: XmlNode<'a, 'input>, depth: usize) {
		if depth >= MAX_NODE_DEPTH {
			return;
		}
		for child in children_tag(parent, "node") {
			if let Some(id) = child.attribute("id") {
				self.nodes_by_id.entry(id).or_insert(child);
			}
			self.index_nodes_recursive(child, depth + 1);
		}
	}
}

/// Parses an `<effect>` element's `<profile_COMMON>` into an [`EffectDef`].
fn parse_effect<'a>(eff: XmlNode<'a, '_>) -> Option<EffectDef<'a>> {
	let profile = child_tag(eff, "profile_COMMON")?;
	let mut local_images = HashMap::default();
	let mut surfaces = HashMap::default();
	let mut samplers = HashMap::default();

	for container in [eff, profile] {
		for img in children_tag(container, "image") {
			if let Some(id) = img.attribute("id")
				&& let Some(path) = read_image_path(img)
			{
				local_images.insert(id, path);
			}
		}
		for param in children_tag(container, "newparam") {
			let Some(sid) = param.attribute("sid") else {
				continue;
			};
			if let Some(surface) = child_tag(param, "surface") {
				if let Some(init) = child_tag(surface, "init_from") {
					let txt = init.child_text();
					let id = strip_hash(&txt);
					if !id.is_empty() {
						surfaces.insert(sid, id.to_owned());
					}
				}
			} else if let Some(sampler) = child_tag(param, "sampler2D") {
				let source = child_tag(sampler, "source")
					.map(|n| n.child_text().trim().to_owned())
					.filter(|s| !s.is_empty());
				let instance_image = child_tag(sampler, "instance_image")
					.and_then(|n| n.attribute("url"))
					.map(strip_hash)
					.filter(|s| !s.is_empty());
				let wrap_s =
					child_tag(sampler, "wrap_s").map_or(Wrap::Repeat, |n| parse_wrap(&n.child_text()));
				let wrap_t =
					child_tag(sampler, "wrap_t").map_or(Wrap::Repeat, |n| parse_wrap(&n.child_text()));
				let filter = parse_filter(
					child_tag(sampler, "magfilter")
						.map(|n| n.child_text())
						.as_deref(),
					child_tag(sampler, "minfilter")
						.map(|n| n.child_text())
						.as_deref(),
				);
				samplers.insert(sid, SamplerDef {
					source,
					instance_image,
					wrap: [wrap_s, wrap_t],
					filter,
				});
			}
		}
	}

	let technique = child_tag(profile, "technique")?;
	let (shader, shader_node) = technique.children().find_map(|n| {
		if !n.is_element() {
			return None;
		}
		let kind = match n.tag_name().name() {
			"phong" => ShaderKind::Phong,
			"blinn" => ShaderKind::Blinn,
			"lambert" => ShaderKind::Lambert,
			"constant" => ShaderKind::Constant,
			_ => return None,
		};
		Some((kind, n))
	})?;

	let diffuse = child_tag(shader_node, "diffuse").and_then(parse_color_or_tex);
	let specular = child_tag(shader_node, "specular").and_then(parse_color_or_tex);
	let emission = child_tag(shader_node, "emission").and_then(parse_color_or_tex);
	let transparent = child_tag(shader_node, "transparent").and_then(|n| {
		let mode = match n.attribute("opaque").map(str::trim) {
			Some("A_ZERO") => OpaqueMode::AZero,
			Some("RGB_ZERO") => OpaqueMode::RgbZero,
			Some("RGB_ONE") => OpaqueMode::RgbOne,
			_ => OpaqueMode::AOne,
		};
		parse_color_or_tex(n).map(|v| (mode, v))
	});
	let transparency = child_tag(shader_node, "transparency").and_then(parse_float_param);
	let shininess = child_tag(shader_node, "shininess").and_then(parse_float_param);
	let bump = find_bump_extra(technique).or_else(|| find_bump_extra(profile));

	Some(EffectDef {
		local_images,
		surfaces,
		samplers,
		shader,
		diffuse,
		specular,
		emission,
		transparent,
		transparency,
		shininess,
		bump,
	})
}

/// Looks for a common `<extra><technique><bump><texture
/// .../></bump></technique></extra>`.
fn find_bump_extra<'a>(parent: XmlNode<'a, '_>) -> Option<ColorOrTex<'a>> {
	for extra in children_tag(parent, "extra") {
		for tech in children_tag(extra, "technique") {
			if let Some(bump) = child_tag(tech, "bump")
				&& let Some(tex) = parse_color_or_tex(bump)
			{
				return Some(tex);
			}
		}
	}
	None
}

/// Parses a `common_color_or_texture_type` element (`<color>` or `<texture>`).
fn parse_color_or_tex<'a>(node: XmlNode<'a, '_>) -> Option<ColorOrTex<'a>> {
	if let Some(tex) = child_tag(node, "texture")
		&& let Some(texture) = tex.attribute("texture")
	{
		let texcoord = tex.attribute("texcoord");
		return Some(ColorOrTex::Texture { texture: texture.trim(), texcoord });
	}
	if let Some(col) = child_tag(node, "color")
		&& let Some(rgba) = parse_f32_color(&col.child_text())
	{
		return Some(ColorOrTex::Color(rgba));
	}
	None
}

/// Parses a `common_float_or_param_type` element (`<float>`).
fn parse_float_param(node: XmlNode<'_, '_>) -> Option<f32> {
	let f = child_tag(node, "float")?
		.child_text()
		.trim()
		.parse::<f32>()
		.ok()?;
	f.is_finite().then_some(f)
}

/// Parses a Collada `<wrap_s>` / `<wrap_t>` mode.
fn parse_wrap(text: &str) -> Wrap {
	match text.trim() {
		"MIRROR" => Wrap::Mirror,
		"CLAMP" | "BORDER" => Wrap::Clamp,
		"NONE" => Wrap::Once,
		_ => Wrap::Repeat,
	}
}

/// Parses Collada `<magfilter>` / `<minfilter>` values.
fn parse_filter(mag: Option<&str>, min: Option<&str>) -> Filter {
	let mag = match mag.map(str::trim) {
		Some("NEAREST") => Sampling::Nearest,
		_ => Sampling::Linear,
	};
	let (min, mip) = match min.map(str::trim) {
		Some("NEAREST") => (Sampling::Nearest, None),
		Some("LINEAR") => (Sampling::Linear, None),
		Some("NEAREST_MIPMAP_NEAREST") => (Sampling::Nearest, Some(Sampling::Nearest)),
		Some("LINEAR_MIPMAP_NEAREST") => (Sampling::Linear, Some(Sampling::Nearest)),
		Some("NEAREST_MIPMAP_LINEAR") => (Sampling::Nearest, Some(Sampling::Linear)),
		_ => (Sampling::Linear, Some(Sampling::Linear)),
	};
	Filter { mag, min, mip }
}

/// A parsed `<source>` float array with its `<accessor>` layout.
struct FloatSource {
	values: Vec<f32>,
	offset: usize,
	stride: usize,
	count:  usize,
	/// Named `<param>` indices. Empty means consecutive columns.
	cols:   Vec<usize>,
}

impl FloatSource {
	/// Reads component `c` of element `index`, bounds-checked.
	fn comp(&self, index: usize, c: usize) -> Option<f32> {
		if index >= self.count {
			return None;
		}
		let col = if self.cols.is_empty() {
			c
		} else {
			*self.cols.get(c)?
		};
		if col >= self.stride {
			return None;
		}
		let base = self.offset.checked_add(index.checked_mul(self.stride)?)?;
		let pos = base.checked_add(col)?;
		let v = *self.values.get(pos)?;
		v.is_finite().then_some(v)
	}

	/// Reads element `index` as a 3D vector.
	fn vec3(&self, index: usize) -> Option<Vec3> {
		Some(Vec3::new(self.comp(index, 0)?, self.comp(index, 1)?, self.comp(index, 2)?))
	}

	/// Reads element `index` as a 2D vector.
	fn vec2(&self, index: usize) -> Option<Vec2> {
		Some(Vec2::new(self.comp(index, 0)?, self.comp(index, 1)?))
	}

	/// Reads element `index` as an RGBA8 vertex color (alpha defaults to 1.0).
	fn rgba8(&self, index: usize) -> Option<Rgba8> {
		let r = self.comp(index, 0)?;
		let g = self.comp(index, 1)?;
		let b = self.comp(index, 2)?;
		let a = self.comp(index, 3).unwrap_or(1.0);
		let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
		Some(Rgba8::new(to_u8(r), to_u8(g), to_u8(b), to_u8(a)))
	}
}

/// A single semantic input inside `<vertices>` or a primitive element.
#[derive(Clone, Debug)]
struct SemInput<'a> {
	semantic: &'a str,
	source:   &'a str,
	offset:   usize,
	set:      Option<u32>,
}

/// Resolved attribute streams for one primitive group.
struct PrimStreams<'a> {
	/// Integers per corner in `<p>`.
	stride: usize,
	pos:    Option<(usize, &'a str)>,
	norm:   Option<(usize, &'a str)>,
	uv0:    Option<(usize, &'a str, u32)>,
	uv1:    Option<(usize, &'a str, u32)>,
	color:  Option<(usize, &'a str)>,
}

/// How a Collada primitive element encodes its topology.
enum PrimData {
	Triangles(Vec<i64>),
	Polylist { vcounts: Vec<usize>, indices: Vec<i64> },
	Polygons(Vec<Vec<i64>>),
	TriFans(Vec<Vec<i64>>),
	TriStrips(Vec<Vec<i64>>),
	Lines(Vec<i64>),
	LineStrips(Vec<Vec<i64>>),
}

/// One primitive group inside a `<mesh>`.
struct PrimGroup<'a> {
	material: Option<&'a str>,
	streams:  PrimStreams<'a>,
	data:     PrimData,
}

/// A parsed `<geometry><mesh>` cached for instancing.
struct ParsedGeometry<'a> {
	sources: HashMap<&'a str, FloatSource>,
	groups:  Vec<PrimGroup<'a>>,
}

/// Parses a `<geometry>` element's `<mesh>` into sources and primitive groups.
fn parse_geometry<'a>(geom: XmlNode<'a, '_>) -> Option<ParsedGeometry<'a>> {
	let mesh = child_tag(geom, "mesh")?;
	let mut sources: HashMap<&'a str, FloatSource> = HashMap::default();
	let mut vertices: HashMap<&'a str, Vec<SemInput<'a>>> = HashMap::default();

	for child in mesh.children() {
		if !child.is_element() {
			continue;
		}
		match child.tag_name().name() {
			"source" => {
				if let Some(id) = child.attribute("id")
					&& let Some(src) = parse_float_source(child)
				{
					sources.insert(id, src);
				}
			},
			"vertices" => {
				if let Some(id) = child.attribute("id") {
					let mut list = Vec::new();
					for inp in children_tag(child, "input") {
						if let (Some(semantic), Some(source)) =
							(inp.attribute("semantic"), inp.attribute("source"))
						{
							let set = inp
								.attribute("set")
								.and_then(|s| s.trim().parse::<u32>().ok());
							list.push(SemInput {
								semantic: semantic.trim(),
								source: strip_hash(source),
								offset: 0,
								set,
							});
						}
					}
					vertices.insert(id, list);
				}
			},
			_ => {},
		}
	}

	let mut groups = Vec::new();
	for child in mesh.children() {
		if !child.is_element() {
			continue;
		}
		let tag = child.tag_name().name();
		if !matches!(
			tag,
			"triangles" | "polylist" | "polygons" | "trifans" | "tristrips" | "lines" | "linestrips"
		) {
			continue;
		}
		let Some(streams) = parse_prim_streams(child, &vertices) else {
			continue;
		};
		let material = child
			.attribute("material")
			.map(str::trim)
			.filter(|s| !s.is_empty());
		let data = match tag {
			"triangles" => {
				let Some(p) = child_tag(child, "p") else {
					continue;
				};
				PrimData::Triangles(parse_ints(&p.child_text()))
			},
			"polylist" => {
				let (Some(vc), Some(p)) = (child_tag(child, "vcount"), child_tag(child, "p")) else {
					continue;
				};
				PrimData::Polylist {
					vcounts: parse_counts(&vc.child_text()),
					indices: parse_ints(&p.child_text()),
				}
			},
			"polygons" => {
				let mut polys = Vec::new();
				for item in child.children() {
					if item.has_tag_name("p") {
						polys.push(parse_ints(&item.child_text()));
					} else if item.has_tag_name("ph")
						&& let Some(outer) = child_tag(item, "p")
					{
						polys.push(parse_ints(&outer.child_text()));
					}
				}
				PrimData::Polygons(polys)
			},
			"trifans" => {
				let fans = children_tag(child, "p")
					.map(|p| parse_ints(&p.child_text()))
					.collect();
				PrimData::TriFans(fans)
			},
			"tristrips" => {
				let strips = children_tag(child, "p")
					.map(|p| parse_ints(&p.child_text()))
					.collect();
				PrimData::TriStrips(strips)
			},
			"lines" => {
				let Some(p) = child_tag(child, "p") else {
					continue;
				};
				PrimData::Lines(parse_ints(&p.child_text()))
			},
			"linestrips" => {
				let strips = children_tag(child, "p")
					.map(|p| parse_ints(&p.child_text()))
					.collect();
				PrimData::LineStrips(strips)
			},
			_ => continue,
		};
		groups.push(PrimGroup { material, streams, data });
	}

	Some(ParsedGeometry { sources, groups })
}

/// Parses a `<source>` element's `<float_array>` and `<accessor>`.
fn parse_float_source(source: XmlNode<'_, '_>) -> Option<FloatSource> {
	let array = child_tag(source, "float_array")?;
	let hint = array
		.attribute("count")
		.and_then(|s| s.trim().parse::<usize>().ok())
		.unwrap_or(0);
	let values = parse_f32s(&array.child_text(), hint, MAX_FLOATS);

	let accessor = child_tag(source, "technique_common").and_then(|tc| child_tag(tc, "accessor"));
	let (offset, stride, count, cols) = if let Some(acc) = accessor {
		let offset = acc
			.attribute("offset")
			.and_then(|s| s.trim().parse::<usize>().ok())
			.unwrap_or(0);
		let mut named_cols = Vec::new();
		let mut param_count = 0usize;
		for param in children_tag(acc, "param") {
			if param
				.attribute("name")
				.is_some_and(|n| !n.trim().is_empty())
			{
				named_cols.push(param_count);
			}
			param_count += 1;
		}
		let stride = acc
			.attribute("stride")
			.and_then(|s| s.trim().parse::<usize>().ok())
			.filter(|&s| s > 0)
			.unwrap_or_else(|| param_count.max(1));
		let avail = values.len().saturating_sub(offset) / stride;
		let count = acc
			.attribute("count")
			.and_then(|s| s.trim().parse::<usize>().ok())
			.map_or(avail, |c| c.min(avail));
		(offset, stride, count, named_cols)
	} else {
		let stride = 3;
		let count = values.len() / stride;
		(0, stride, count, Vec::new())
	};

	Some(FloatSource { values, offset, stride, count, cols })
}

/// Resolves `<input>` children on a primitive element (expanding `VERTEX`
/// through `vertices`).
fn parse_prim_streams<'a>(
	prim: XmlNode<'a, '_>,
	vertices: &HashMap<&'a str, Vec<SemInput<'a>>>,
) -> Option<PrimStreams<'a>> {
	let mut raw = Vec::new();
	let mut max_offset = 0usize;
	for inp in children_tag(prim, "input") {
		let (Some(semantic), Some(source)) = (inp.attribute("semantic"), inp.attribute("source"))
		else {
			continue;
		};
		let offset = inp
			.attribute("offset")
			.and_then(|s| s.trim().parse::<usize>().ok())
			.unwrap_or(0);
		let set = inp
			.attribute("set")
			.and_then(|s| s.trim().parse::<u32>().ok());
		max_offset = max_offset.max(offset);
		raw.push(SemInput { semantic: semantic.trim(), source: strip_hash(source), offset, set });
	}
	if raw.is_empty() {
		return None;
	}
	let stride = max_offset.checked_add(1)?;

	let mut pos = None;
	let mut norm = None;
	let mut color = None;
	let mut uvs: Vec<(u32, usize, &'a str)> = Vec::new();

	// Apply `<vertices>` inputs first so explicit primitive-level inputs
	// override them.
	for inp in &raw {
		if inp.semantic == "VERTEX"
			&& let Some(v_inputs) = vertices.get(inp.source)
		{
			for vi in v_inputs {
				match vi.semantic {
					"POSITION" => pos = Some((inp.offset, vi.source)),
					"NORMAL" => norm = Some((inp.offset, vi.source)),
					"COLOR" => color = Some((inp.offset, vi.source)),
					"TEXCOORD" => uvs.push((vi.set.unwrap_or(0), inp.offset, vi.source)),
					_ => {},
				}
			}
		}
	}
	for inp in &raw {
		match inp.semantic {
			"POSITION" => pos = Some((inp.offset, inp.source)),
			"NORMAL" => norm = Some((inp.offset, inp.source)),
			"COLOR" => color = Some((inp.offset, inp.source)),
			"TEXCOORD" => {
				let set = inp.set.unwrap_or(0);
				if let Some(slot) = uvs.iter_mut().find(|(s, ..)| *s == set) {
					*slot = (set, inp.offset, inp.source);
				} else {
					uvs.push((set, inp.offset, inp.source));
				}
			},
			_ => {},
		}
	}
	pos?;
	uvs.sort_by_key(|(set, ..)| *set);
	let uv0 = uvs.first().map(|&(set, off, src)| (off, src, set));
	let uv1 = uvs.get(1).map(|&(set, off, src)| (off, src, set));

	Some(PrimStreams { stride, pos, norm, uv0, uv1, color })
}

/// Parses a 16-float row-major Collada `<matrix>` into a column-major `DMat4`.
fn parse_row_major_matrix(text: &str) -> Option<DMat4> {
	let m = parse_f64_exact::<16>(text)?;
	Some(DMat4::from_cols(
		DVec4::new(m[0], m[4], m[8], m[12]),
		DVec4::new(m[1], m[5], m[9], m[13]),
		DVec4::new(m[2], m[6], m[10], m[14]),
		DVec4::new(m[3], m[7], m[11], m[15]),
	))
}

/// Computes a `<node>` element's local transform by post-multiplying its
/// transform child elements (`<matrix>`, `<translate>`, `<rotate>`, `<scale>`,
/// `<lookat>`, `<skew>`) in document order.
fn node_local_transform(node: XmlNode<'_, '_>) -> DMat4 {
	let mut local = DMat4::IDENTITY;
	for child in node.children() {
		if !child.is_element() {
			continue;
		}
		let step = match child.tag_name().name() {
			"matrix" => parse_row_major_matrix(&child.child_text()),
			"translate" => parse_f64_exact::<3>(&child.child_text())
				.map(|[x, y, z]| DMat4::from_translation(DVec3::new(x, y, z))),
			"rotate" => parse_f64_exact::<4>(&child.child_text()).map(|[ax, ay, az, deg]| {
				let axis = DVec3::new(ax, ay, az);
				let len_sq = axis.length_squared();
				if len_sq > 1e-18 && len_sq.is_finite() {
					let unit_axis = axis / len_sq.sqrt();
					if unit_axis.is_finite() {
						DMat4::from_axis_angle(unit_axis, deg.to_radians())
					} else {
						DMat4::IDENTITY
					}
				} else {
					DMat4::IDENTITY
				}
			}),
			"scale" => parse_f64_exact::<3>(&child.child_text())
				.map(|[sx, sy, sz]| DMat4::from_diagonal(DVec4::new(sx, sy, sz, 1.0))),
			"lookat" => parse_f64_exact::<9>(&child.child_text()).and_then(|v| {
				let eye = DVec3::new(v[0], v[1], v[2]);
				let center = DVec3::new(v[3], v[4], v[5]);
				let up = DVec3::new(v[6], v[7], v[8]);
				let f = center - eye;
				if f.length_squared() <= 1e-18 {
					return None;
				}
				let f = f.normalize();
				let s = f.cross(up);
				if s.length_squared() <= 1e-18 {
					return None;
				}
				let s = s.normalize();
				let u = s.cross(f);
				Some(DMat4::from_cols(s.extend(0.0), u.extend(0.0), (-f).extend(0.0), eye.extend(1.0)))
			}),
			"skew" => parse_f64_exact::<7>(&child.child_text()).and_then(|v| {
				let rot = DVec3::new(v[1], v[2], v[3]);
				let trans = DVec3::new(v[4], v[5], v[6]);
				if rot.length_squared() <= 1e-18 || trans.length_squared() <= 1e-18 {
					return None;
				}
				let r = rot.normalize();
				let t = trans.normalize();
				let k = v[0].to_radians().tan();
				if !k.is_finite() {
					return None;
				}
				let c0 = DVec3::X + t * (k * r.x);
				let c1 = DVec3::Y + t * (k * r.y);
				let c2 = DVec3::Z + t * (k * r.z);
				Some(DMat4::from_cols(c0.extend(0.0), c1.extend(0.0), c2.extend(0.0), DVec4::W))
			}),
			_ => None,
		};
		if let Some(m) = step
			&& m.is_finite()
		{
			local *= m;
		}
	}
	local
}

/// Material binding parsed from `<instance_material>`.
struct MaterialBinding<'a> {
	/// Target `<material id="...">` (without `#`).
	target_id:   &'a str,
	/// `semantic` (e.g. `"UVMap"`) -> `input_set` (e.g. `0`, `1`).
	uv_bindings: HashMap<&'a str, u32>,
}

/// Parses `<bind_material><technique_common><instance_material ...>` on an
/// `<instance_geometry>` or `<instance_controller>`.
fn parse_bind_material<'a>(instance: XmlNode<'a, '_>) -> HashMap<&'a str, MaterialBinding<'a>> {
	let mut map = HashMap::default();
	let Some(bind) = child_tag(instance, "bind_material") else {
		return map;
	};
	let Some(tc) = child_tag(bind, "technique_common") else {
		return map;
	};
	for inst_mat in children_tag(tc, "instance_material") {
		let (Some(symbol), Some(target)) =
			(inst_mat.attribute("symbol"), inst_mat.attribute("target"))
		else {
			continue;
		};
		let mut uv_bindings = HashMap::default();
		for bvi in children_tag(inst_mat, "bind_vertex_input") {
			if let Some(semantic) = bvi.attribute("semantic") {
				let input_set = bvi
					.attribute("input_set")
					.and_then(|s| s.trim().parse::<u32>().ok())
					.unwrap_or(0);
				uv_bindings.insert(semantic.trim(), input_set);
			}
		}
		map.insert(symbol.trim(), MaterialBinding { target_id: strip_hash(target), uv_bindings });
	}
	map
}

/// Whether `path` carries a non-local URL scheme (`http:`, `https:`, etc.).
fn is_remote_url(path: &str) -> bool {
	path.split_once(':').is_some_and(|(scheme, _)| {
		scheme.len() > 1
			&& scheme
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b == b'+')
	})
}

/// Assembles the scene into one [`Mesh`].
struct Builder<'d, 'a, 'input> {
	doc:        &'d DocIndex<'a, 'input>,
	files:      &'d Files,
	mesh:       Mesh,
	groups:     Groups,
	uvs:        Vec<Vec2>,
	has_uvs:    bool,
	uvs1:       Vec<Vec2>,
	has_uvs1:   bool,
	colors:     Vec<Rgba8>,
	has_colors: bool,
	geom_cache: HashMap<&'a str, Option<Rc<ParsedGeometry<'a>>>>,
	mat_cache:  HashMap<(String, Option<u32>, Option<u32>), usize>,
	tri:        Triangulator,
	visits:     usize,
}

impl<'d, 'a, 'input> Builder<'d, 'a, 'input> {
	fn new(doc: &'d DocIndex<'a, 'input>, files: &'d Files) -> Self {
		Self {
			doc,
			files,
			mesh: Mesh::default(),
			groups: Groups::default(),
			uvs: Vec::new(),
			has_uvs: false,
			uvs1: Vec::new(),
			has_uvs1: false,
			colors: Vec::new(),
			has_colors: false,
			geom_cache: HashMap::default(),
			mat_cache: HashMap::default(),
			tri: Triangulator::default(),
			visits: 0,
		}
	}

	fn run(&mut self) {
		let scene = self
			.doc
			.scene_url
			.and_then(|id| self.doc.visual_scenes.get(id).copied())
			.or(self.doc.first_visual_scene);
		if let Some(scene) = scene {
			let mut active = Vec::new();
			for node in children_tag(scene, "node") {
				self.visit_node(node, self.doc.asset_transform, 0, &mut active);
			}
		} else {
			let empty_bindings = HashMap::default();
			for &geom_id in &self.doc.geometry_order {
				self.emit_geometry(geom_id, self.doc.asset_transform, &empty_bindings);
			}
		}
	}

	fn finish(mut self) -> Mesh {
		let (indices, parts) = self.groups.finish();
		self.mesh.indices = indices;
		self.mesh.parts = parts;
		self.mesh.stats.vertices = self.mesh.positions.len();
		if self.has_uvs {
			self.uvs.resize(self.mesh.positions.len(), Vec2::ZERO);
			self.mesh.uvs = Some(self.uvs);
		}
		if self.has_uvs1 {
			self.uvs1.resize(self.mesh.positions.len(), Vec2::ZERO);
			self.mesh.uvs1 = Some(self.uvs1);
		}
		if self.has_colors {
			self.colors.resize(self.mesh.positions.len(), WHITE);
			self.mesh.colors = Some(self.colors);
		}
		self.mesh
	}

	fn visit_node(
		&mut self,
		node: XmlNode<'a, 'input>,
		parent_world: DMat4,
		depth: usize,
		active: &mut Vec<&'a str>,
	) {
		if depth >= MAX_NODE_DEPTH || self.visits >= MAX_VISITS {
			self.mesh.stats.skipped += 1;
			return;
		}
		self.visits += 1;

		let node_id = node.attribute("id");
		if let Some(id) = node_id {
			if active.contains(&id) {
				self.mesh.stats.skipped += 1;
				return;
			}
			active.push(id);
		}

		let local = node_local_transform(node);
		let world = parent_world * local;

		for child in node.children() {
			if !child.is_element() {
				continue;
			}
			match child.tag_name().name() {
				"instance_geometry" => {
					if let Some(url) = child.attribute("url") {
						let bindings = parse_bind_material(child);
						self.emit_geometry(strip_hash(url), world, &bindings);
					}
				},
				"instance_controller" => {
					if let Some(url) = child.attribute("url")
						&& let Some(ctrl) = self.doc.controllers.get(strip_hash(url))
					{
						let bindings = parse_bind_material(child);
						self.emit_geometry(ctrl.geometry_id, world * ctrl.bind_shape_matrix, &bindings);
					}
				},
				"instance_node" => {
					if let Some(url) = child.attribute("url")
						&& let Some(&target) = self.doc.nodes_by_id.get(strip_hash(url))
					{
						self.visit_node(target, world, depth + 1, active);
					}
				},
				"instance_camera" => {
					if self.mesh.viewpoint.is_none()
						&& let Some(url) = child.attribute("url")
						&& let Some(&cam) = self.doc.cameras.get(strip_hash(url))
					{
						self.set_viewpoint(cam, world);
					}
				},
				"node" => {
					self.visit_node(child, world, depth + 1, active);
				},
				_ => {},
			}
		}

		if node_id.is_some() {
			active.pop();
		}
	}

	fn set_viewpoint(&mut self, cam: CameraDef, world: DMat4) {
		let position = world.transform_point3(DVec3::ZERO).as_vec3();
		let direction = world
			.transform_vector3(DVec3::NEG_Z)
			.as_vec3()
			.normalize_or_zero();
		let up = world
			.transform_vector3(DVec3::Y)
			.as_vec3()
			.normalize_or_zero();
		if !position.is_finite() || direction == Vec3::ZERO || up == Vec3::ZERO {
			return;
		}
		self.mesh.viewpoint = Some(Viewpoint {
			position,
			direction,
			up,
			fov: cam.fov_y.unwrap_or(std::f32::consts::FRAC_PI_4),
			ortho: cam.ortho,
			name: None,
			description: String::new(),
			jump: true,
		});
	}

	fn geometry(&mut self, id: &'a str) -> Option<Rc<ParsedGeometry<'a>>> {
		if let Some(cached) = self.geom_cache.get(id) {
			return cached.clone();
		}
		let parsed = self
			.doc
			.geometries
			.get(id)
			.copied()
			.and_then(parse_geometry)
			.map(Rc::new);
		self.geom_cache.insert(id, parsed.clone());
		parsed
	}

	fn emit_geometry(
		&mut self,
		geom_id: &'a str,
		world: DMat4,
		bindings: &HashMap<&'a str, MaterialBinding<'a>>,
	) {
		let Some(geom) = self.geometry(geom_id) else {
			self.mesh.stats.skipped += 1;
			return;
		};

		let m3 = DMat3::from_mat4(world);
		let det = m3.determinant();
		let mirrored = det < 0.0;
		// Cofactor matrix = det(M) * M^{-T}; negating when det < 0 preserves
		// outward normal orientation without ever dividing by a tiny determinant.
		let c0 = m3.y_axis.cross(m3.z_axis);
		let c1 = m3.z_axis.cross(m3.x_axis);
		let c2 = m3.x_axis.cross(m3.y_axis);
		let normal_mat = if mirrored {
			DMat3::from_cols(-c0, -c1, -c2)
		} else {
			DMat3::from_cols(c0, c1, c2)
		};

		let mut tri_scratch = Vec::new();
		let mut poly_verts = Vec::new();
		let mut poly_pos = Vec::new();

		for group in &geom.groups {
			let uv0_set = group.streams.uv0.map(|(_, _, s)| s);
			let uv1_set = group.streams.uv1.map(|(_, _, s)| s);
			let material = group
				.material
				.map(|sym| self.resolve_material(sym, bindings, uv0_set, uv1_set));
			let mapped = group.streams.uv0.is_some();

			let mut vert_cache: HashMap<(u32, u32, u32, u32, u32), u32> = HashMap::default();
			let stride = group.streams.stride;

			match &group.data {
				PrimData::Triangles(ints) => {
					let corner_count = ints.len() / stride;
					for tri_idx in (0..corner_count / 3).map(|k| k * 3) {
						let Some(a) = self.push_corner(
							&geom.sources,
							&group.streams,
							ints,
							tri_idx,
							world,
							normal_mat,
							&mut vert_cache,
						) else {
							self.mesh.stats.skipped += 1;
							continue;
						};
						let Some(b) = self.push_corner(
							&geom.sources,
							&group.streams,
							ints,
							tri_idx + 1,
							world,
							normal_mat,
							&mut vert_cache,
						) else {
							self.mesh.stats.skipped += 1;
							continue;
						};
						let Some(c) = self.push_corner(
							&geom.sources,
							&group.streams,
							ints,
							tri_idx + 2,
							world,
							normal_mat,
							&mut vert_cache,
						) else {
							self.mesh.stats.skipped += 1;
							continue;
						};
						self.emit_triangle(a, b, c, mirrored, mapped, material);
						self.mesh.stats.faces += 1;
					}
				},
				PrimData::Polylist { vcounts, indices } => {
					let mut corner_cursor = 0usize;
					let total_corners = indices.len() / stride;
					for &vc in vcounts {
						let Some(end) = corner_cursor.checked_add(vc) else {
							self.mesh.stats.skipped += 1;
							break;
						};
						if end > total_corners {
							self.mesh.stats.skipped += 1;
							break;
						}
						self.emit_polygon(
							&geom.sources,
							&group.streams,
							indices,
							corner_cursor,
							vc,
							world,
							normal_mat,
							mirrored,
							mapped,
							material,
							&mut vert_cache,
							&mut poly_verts,
							&mut poly_pos,
							&mut tri_scratch,
						);
						corner_cursor = end;
					}
				},
				PrimData::Polygons(polys) => {
					for ints in polys {
						let vc = ints.len() / stride;
						self.emit_polygon(
							&geom.sources,
							&group.streams,
							ints,
							0,
							vc,
							world,
							normal_mat,
							mirrored,
							mapped,
							material,
							&mut vert_cache,
							&mut poly_verts,
							&mut poly_pos,
							&mut tri_scratch,
						);
					}
				},
				PrimData::TriFans(fans) => {
					for ints in fans {
						let n = ints.len() / stride;
						if n < 3 {
							self.mesh.stats.skipped += 1;
							continue;
						}
						let Some(v0) = self.push_corner(
							&geom.sources,
							&group.streams,
							ints,
							0,
							world,
							normal_mat,
							&mut vert_cache,
						) else {
							self.mesh.stats.skipped += 1;
							continue;
						};
						let Some(mut prev) = self.push_corner(
							&geom.sources,
							&group.streams,
							ints,
							1,
							world,
							normal_mat,
							&mut vert_cache,
						) else {
							self.mesh.stats.skipped += 1;
							continue;
						};
						for k in 2..n {
							let Some(curr) = self.push_corner(
								&geom.sources,
								&group.streams,
								ints,
								k,
								world,
								normal_mat,
								&mut vert_cache,
							) else {
								self.mesh.stats.skipped += 1;
								break;
							};
							self.emit_triangle(v0, prev, curr, mirrored, mapped, material);
							self.mesh.stats.faces += 1;
							prev = curr;
						}
					}
				},
				PrimData::TriStrips(strips) => {
					for ints in strips {
						let n = ints.len() / stride;
						if n < 3 {
							self.mesh.stats.skipped += 1;
							continue;
						}
						poly_verts.clear();
						let mut ok = true;
						for k in 0..n {
							if let Some(v) = self.push_corner(
								&geom.sources,
								&group.streams,
								ints,
								k,
								world,
								normal_mat,
								&mut vert_cache,
							) {
								poly_verts.push(v);
							} else {
								ok = false;
								break;
							}
						}
						if !ok {
							self.mesh.stats.skipped += 1;
							continue;
						}
						for k in 0..poly_verts.len() - 2 {
							let (a, b, c) = if k % 2 == 0 {
								(poly_verts[k], poly_verts[k + 1], poly_verts[k + 2])
							} else {
								(poly_verts[k + 1], poly_verts[k], poly_verts[k + 2])
							};
							self.emit_triangle(a, b, c, mirrored, mapped, material);
							self.mesh.stats.faces += 1;
						}
					}
				},
				PrimData::Lines(ints) => {
					let corner_count = ints.len() / stride;
					for seg_idx in (0..corner_count / 2).map(|k| k * 2) {
						let (Some(a), Some(b)) = (
							self.push_corner(
								&geom.sources,
								&group.streams,
								ints,
								seg_idx,
								world,
								normal_mat,
								&mut vert_cache,
							),
							self.push_corner(
								&geom.sources,
								&group.streams,
								ints,
								seg_idx + 1,
								world,
								normal_mat,
								&mut vert_cache,
							),
						) else {
							self.mesh.stats.skipped += 1;
							continue;
						};
						let target = if mapped {
							self.groups.target(Primitive::Lines, material)
						} else {
							self.groups.target_unmapped(Primitive::Lines, material)
						};
						target.extend([a, b]);
						self.mesh.stats.lines += 1;
					}
				},
				PrimData::LineStrips(strips) => {
					for ints in strips {
						let n = ints.len() / stride;
						if n < 2 {
							self.mesh.stats.skipped += 1;
							continue;
						}
						let Some(mut prev) = self.push_corner(
							&geom.sources,
							&group.streams,
							ints,
							0,
							world,
							normal_mat,
							&mut vert_cache,
						) else {
							self.mesh.stats.skipped += 1;
							continue;
						};
						for k in 1..n {
							let Some(curr) = self.push_corner(
								&geom.sources,
								&group.streams,
								ints,
								k,
								world,
								normal_mat,
								&mut vert_cache,
							) else {
								self.mesh.stats.skipped += 1;
								break;
							};
							let target = if mapped {
								self.groups.target(Primitive::Lines, material)
							} else {
								self.groups.target_unmapped(Primitive::Lines, material)
							};
							target.extend([prev, curr]);
							self.mesh.stats.lines += 1;
							prev = curr;
						}
					}
				},
			}
		}
	}

	fn emit_polygon(
		&mut self,
		sources: &HashMap<&'a str, FloatSource>,
		streams: &PrimStreams<'a>,
		ints: &[i64],
		start_corner: usize,
		vc: usize,
		world: DMat4,
		normal_mat: DMat3,
		mirrored: bool,
		mapped: bool,
		material: Option<usize>,
		vert_cache: &mut HashMap<(u32, u32, u32, u32, u32), u32>,
		poly_verts: &mut Vec<u32>,
		poly_pos: &mut Vec<Vec3>,
		tri_scratch: &mut Vec<u32>,
	) {
		if vc < 3 {
			self.mesh.stats.skipped += 1;
			return;
		}
		poly_verts.clear();
		poly_pos.clear();
		for k in 0..vc {
			let Some(v) = self.push_corner(
				sources,
				streams,
				ints,
				start_corner + k,
				world,
				normal_mat,
				vert_cache,
			) else {
				self.mesh.stats.skipped += 1;
				return;
			};
			poly_verts.push(v);
			poly_pos.push(self.mesh.positions[v as usize]);
		}
		if vc == 3 {
			self.emit_triangle(
				poly_verts[0],
				poly_verts[1],
				poly_verts[2],
				mirrored,
				mapped,
				material,
			);
			self.mesh.stats.faces += 1;
			return;
		}
		tri_scratch.clear();
		let count = self.tri.run(poly_pos, tri_scratch);
		if count == 0 {
			self.mesh.stats.skipped += 1;
			return;
		}
		for tri in tri_scratch.as_chunks::<3>().0 {
			let a = poly_verts[tri[0] as usize];
			let b = poly_verts[tri[1] as usize];
			let c = poly_verts[tri[2] as usize];
			self.emit_triangle(a, b, c, mirrored, mapped, material);
		}
		self.mesh.stats.faces += 1;
	}

	fn emit_triangle(
		&mut self,
		a: u32,
		b: u32,
		c: u32,
		mirrored: bool,
		mapped: bool,
		material: Option<usize>,
	) {
		let tri = if mirrored { [a, c, b] } else { [a, b, c] };
		let target = if mapped {
			self.groups.target(Primitive::Triangles, material)
		} else {
			self.groups.target_unmapped(Primitive::Triangles, material)
		};
		target.extend(tri);
		self.mesh.stats.triangles += 1;
	}

	/// Reads corner `corner` from `ints`, deduplicating into `self.mesh`.
	fn push_corner(
		&mut self,
		sources: &HashMap<&'a str, FloatSource>,
		streams: &PrimStreams<'a>,
		ints: &[i64],
		corner: usize,
		world: DMat4,
		normal_mat: DMat3,
		vert_cache: &mut HashMap<(u32, u32, u32, u32, u32), u32>,
	) -> Option<u32> {
		let base = corner.checked_mul(streams.stride)?;
		let read_idx = |offset: usize| -> Option<u32> {
			let raw = *ints.get(base.checked_add(offset)?)?;
			u32::try_from(raw).ok()
		};

		let (pos_off, pos_src_id) = streams.pos?;
		let pos_idx = read_idx(pos_off)?;
		let norm_idx = match streams.norm {
			Some((off, _)) => read_idx(off).unwrap_or(NONE),
			None => NONE,
		};
		let uv0_idx = match streams.uv0 {
			Some((off, ..)) => read_idx(off).unwrap_or(NONE),
			None => NONE,
		};
		let uv1_idx = match streams.uv1 {
			Some((off, ..)) => read_idx(off).unwrap_or(NONE),
			None => NONE,
		};
		let col_idx = match streams.color {
			Some((off, _)) => read_idx(off).unwrap_or(NONE),
			None => NONE,
		};

		let key = (pos_idx, norm_idx, uv0_idx, uv1_idx, col_idx);
		if let Some(&existing) = vert_cache.get(&key) {
			return Some(existing);
		}
		if self.mesh.positions.len() >= MAX_VERTICES {
			return None;
		}

		let raw_pos = sources.get(pos_src_id)?.vec3(pos_idx as usize)?;
		let pos = world.transform_point3(raw_pos.as_dvec3()).as_vec3();
		if !pos.is_finite() {
			return None;
		}

		let norm = if norm_idx != NONE
			&& let Some((_, norm_src_id)) = streams.norm
			&& let Some(raw_n) = sources
				.get(norm_src_id)
				.and_then(|s| s.vec3(norm_idx as usize))
		{
			let n = (normal_mat * raw_n.as_dvec3()).as_vec3();
			if n.is_finite() {
				n.normalize_or_zero()
			} else {
				Vec3::ZERO
			}
		} else {
			Vec3::ZERO
		};

		let uv0 = if uv0_idx != NONE
			&& let Some((_, uv_src_id, _)) = streams.uv0
		{
			sources
				.get(uv_src_id)
				.and_then(|s| s.vec2(uv0_idx as usize))
		} else {
			None
		};
		let uv1 = if uv1_idx != NONE
			&& let Some((_, uv_src_id, _)) = streams.uv1
		{
			sources
				.get(uv_src_id)
				.and_then(|s| s.vec2(uv1_idx as usize))
		} else {
			None
		};
		let col = if col_idx != NONE
			&& let Some((_, col_src_id)) = streams.color
		{
			sources
				.get(col_src_id)
				.and_then(|s| s.rgba8(col_idx as usize))
		} else {
			None
		};

		let idx = u32::try_from(self.mesh.positions.len()).ok()?;
		self.mesh.positions.push(pos);
		self.mesh.normals.push(norm);
		if let Some(uv) = uv0 {
			if !self.has_uvs {
				self.uvs.resize(idx as usize, Vec2::ZERO);
				self.has_uvs = true;
			}
			self.uvs.push(uv);
		} else if self.has_uvs {
			self.uvs.push(Vec2::ZERO);
		}
		if let Some(uv) = uv1 {
			if !self.has_uvs1 {
				self.uvs1.resize(idx as usize, Vec2::ZERO);
				self.has_uvs1 = true;
			}
			self.uvs1.push(uv);
		} else if self.has_uvs1 {
			self.uvs1.push(Vec2::ZERO);
		}
		if let Some(c) = col {
			if !self.has_colors {
				self.colors.resize(idx as usize, WHITE);
				self.has_colors = true;
			}
			self.colors.push(c);
		} else if self.has_colors {
			self.colors.push(WHITE);
		}
		vert_cache.insert(key, idx);
		Some(idx)
	}

	/// Resolves a primitive's `material` symbol through `<bind_material>` and
	/// `<library_materials>` / `<library_effects>`, interning into
	/// `self.mesh.materials`.
	fn resolve_material(
		&mut self,
		symbol: &'a str,
		bindings: &HashMap<&'a str, MaterialBinding<'a>>,
		uv0_set: Option<u32>,
		uv1_set: Option<u32>,
	) -> usize {
		let binding = bindings.get(symbol);
		let mat_id = binding.map_or(symbol, |b| b.target_id);
		let cache_key = (mat_id.to_owned(), uv0_set, uv1_set);
		if let Some(&idx) = self.mat_cache.get(&cache_key) {
			return idx;
		}

		let mat = if let Some(mat_def) = self
			.doc
			.materials
			.get(mat_id)
			.or_else(|| self.doc.materials.values().find(|m| m.name == mat_id))
		{
			if let Some(effect) = mat_def.effect_id.and_then(|eid| self.doc.effects.get(eid)) {
				self.build_material(&mat_def.name, effect, binding, uv0_set, uv1_set)
			} else {
				Material::defined(mat_def.name.clone())
			}
		} else {
			Material::named(mat_id.to_owned())
		};

		let idx = self.mesh.materials.len();
		self.mesh.materials.push(mat);
		self.mat_cache.insert(cache_key, idx);
		idx
	}

	fn build_material(
		&mut self,
		name: &str,
		effect: &EffectDef<'a>,
		binding: Option<&MaterialBinding<'a>>,
		uv0_set: Option<u32>,
		uv1_set: Option<u32>,
	) -> Material {
		let mut mat = Material::defined(name.to_owned());
		match effect.shader {
			ShaderKind::Constant => {
				mat.unlit = true;
				mat.specular = Some([0.0; 3]);
			},
			ShaderKind::Lambert => {
				mat.specular = Some([0.0; 3]);
			},
			ShaderKind::Phong | ShaderKind::Blinn => {},
		}

		if let Some(diffuse) = &effect.diffuse {
			match diffuse {
				ColorOrTex::Color([r, g, b, _]) => {
					mat.diffuse = Some([r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]);
				},
				ColorOrTex::Texture { texture, texcoord } => {
					mat.diffuse_map =
						self.resolve_texture(effect, texture, *texcoord, binding, uv0_set, uv1_set);
				},
			}
		}

		if matches!(effect.shader, ShaderKind::Phong | ShaderKind::Blinn)
			&& let Some(specular) = &effect.specular
		{
			match specular {
				ColorOrTex::Color([r, g, b, _]) => {
					mat.specular = Some([r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]);
				},
				ColorOrTex::Texture { texture, texcoord } => {
					mat.specular_map =
						self.resolve_texture(effect, texture, *texcoord, binding, uv0_set, uv1_set);
					mat.specular = Some([1.0; 3]);
				},
			}
		}

		if let Some(s) = effect.shininess
			&& s.is_finite()
			&& s >= 0.0
		{
			mat.shininess = Some(s);
		}

		if let Some(emission) = &effect.emission {
			match emission {
				ColorOrTex::Color([r, g, b, _]) => {
					if *r > 0.0 || *g > 0.0 || *b > 0.0 {
						mat.emissive = Some([r.max(0.0), g.max(0.0), b.max(0.0)]);
					}
				},
				ColorOrTex::Texture { texture, texcoord } => {
					mat.emissive_map =
						self.resolve_texture(effect, texture, *texcoord, binding, uv0_set, uv1_set);
					mat.emissive = Some([1.0; 3]);
				},
			}
		}

		if let Some(bump) = &effect.bump
			&& let ColorOrTex::Texture { texture, texcoord } = bump
		{
			mat.bump_map = self.resolve_texture(effect, texture, *texcoord, binding, uv0_set, uv1_set);
		}

		// Transparency per Collada 1.4.1 / 1.5.0 spec:
		// A_ONE (default): opacity = transparent.a * transparency
		// A_ZERO:          opacity = 1 - transparent.a * transparency
		// RGB_ZERO:        opacity = 1 - lum(transparent.rgb) * transparency
		// RGB_ONE:         opacity = lum(transparent.rgb) * transparency
		if effect.transparent.is_some() || effect.transparency.is_some() {
			let t = effect.transparency.unwrap_or(1.0).clamp(0.0, 1.0);
			match &effect.transparent {
				Some((mode, ColorOrTex::Color([r, g, b, a]))) => {
					let lum = 0.212_671 * r + 0.715_160 * g + 0.072_169 * b;
					let opacity = match mode {
						OpaqueMode::AOne => a * t,
						OpaqueMode::AZero => 1.0 - a * t,
						OpaqueMode::RgbZero => 1.0 - lum * t,
						OpaqueMode::RgbOne => lum * t,
					};
					mat.opacity = opacity.clamp(0.0, 1.0);
				},
				Some((mode, ColorOrTex::Texture { texture, texcoord })) => {
					if let Some(mut map) =
						self.resolve_texture(effect, texture, *texcoord, binding, uv0_set, uv1_set)
					{
						match mode {
							OpaqueMode::AOne => {
								map.channel = Some(Channel::A);
							},
							OpaqueMode::AZero => {
								map.channel = Some(Channel::A);
								map.invert = true;
							},
							OpaqueMode::RgbZero => {
								map.channel = Some(Channel::Luminance);
								map.invert = true;
							},
							OpaqueMode::RgbOne => {
								map.channel = Some(Channel::Luminance);
							},
						}
						mat.opacity_map = Some(map);
					}
					mat.opacity = match mode {
						OpaqueMode::AOne | OpaqueMode::RgbOne => t,
						OpaqueMode::AZero | OpaqueMode::RgbZero => 1.0,
					};
				},
				None => {
					// Default `<transparent>` is `(0, 0, 0, 1)` with
					// `opaque="A_ONE"`.
					mat.opacity = t;
				},
			}
			if mat.opacity < 1.0 {
				mat.alpha_mode = AlphaMode::Auto;
			}
		}

		mat
	}

	/// Resolves a `<texture texture="..." texcoord="..."/>` via sampler ->
	/// surface -> image -> `Files` / `Mesh::requires`.
	fn resolve_texture(
		&mut self,
		effect: &EffectDef<'a>,
		texture_ref: &'a str,
		texcoord: Option<&'a str>,
		binding: Option<&MaterialBinding<'a>>,
		uv0_set: Option<u32>,
		uv1_set: Option<u32>,
	) -> Option<Map> {
		let (image_id, wrap, filter) = if let Some(sampler) = effect.samplers.get(texture_ref) {
			let img_id = if let Some(inst) = sampler.instance_image {
				inst.to_owned()
			} else {
				let src = sampler.source.as_deref()?;
				effect
					.surfaces
					.get(src)
					.cloned()
					.unwrap_or_else(|| src.to_owned())
			};
			(img_id, sampler.wrap, sampler.filter)
		} else if let Some(img_id) = effect.surfaces.get(texture_ref) {
			(img_id.clone(), [Wrap::Repeat; 2], Filter::LINEAR)
		} else {
			(texture_ref.to_owned(), [Wrap::Repeat; 2], Filter::LINEAR)
		};

		let raw_path = effect
			.local_images
			.get(image_id.as_str())
			.or_else(|| self.doc.images.get(image_id.as_str()))?;

		let source = self.resolve_image_source(raw_path)?;
		let mut map = Map::new(source);
		map.wrap = wrap;
		map.filter = filter;
		if let Some(tc) = texcoord
			&& let Some(b) = binding
			&& let Some(&input_set) = b.uv_bindings.get(tc)
			&& uv1_set == Some(input_set)
			&& uv0_set != Some(input_set)
		{
			map.uv_set = 1;
		}
		Some(map)
	}

	/// Resolves an image `<init_from>` path against `self.files`, recording
	/// unknown local paths in `self.mesh.requires`.
	fn resolve_image_source(&mut self, raw_path: &str) -> Option<MapSource> {
		let raw = raw_path.trim();
		if raw.is_empty() {
			return None;
		}
		if strip_scheme(raw).is_some() {
			let data = DataUrl::parse(raw)?;
			let bytes = data.decode().ok()?;
			return Some(MapSource::Encoded {
				name:  data.media_type().to_owned(),
				bytes: Arc::from(bytes.into_owned()),
			});
		}

		let decoded = percent::decode_str_lossy(raw);
		let resolved = resolve("", &decoded);
		if resolved.is_empty() {
			return None;
		}
		if is_remote_url(&resolved) {
			return Some(MapSource::Files(vec![resolved]));
		}

		match self.files.get(&resolved) {
			Lookup::Found(bytes) => {
				Some(MapSource::Encoded { name: resolved, bytes: Arc::from(bytes) })
			},
			Lookup::Unknown => {
				if !self.mesh.requires.contains(&resolved) {
					self.mesh.requires.push(resolved.clone());
				}
				Some(MapSource::Files(file_candidates(resolved)))
			},
			Lookup::Absent => Some(MapSource::Files(file_candidates(resolved))),
		}
	}
}

/// Candidate file paths for a texture: its resolved path, then bare filename.
fn file_candidates(resolved: String) -> Vec<String> {
	let mut paths = vec![resolved.clone()];
	if let Some((_, file)) = resolved.rsplit_once('/')
		&& !file.is_empty()
	{
		paths.push(file.to_owned());
	}
	paths
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Format, parse as parse_mesh};

	/// Minimal Collada wrapper around custom `<asset>`, libraries and scene.
	fn wrap_dae(body: &str) -> Vec<u8> {
		format!(
			r#"<?xml version="1.0" encoding="utf-8"?>
<COLLADA xmlns="http://www.collada.org/2005/11/COLLADASchema" version="1.4.1">
{body}
</COLLADA>"#
		)
		.into_bytes()
	}

	fn approx_vec3(a: Vec3, b: Vec3) -> bool {
		(a - b).length() < 1e-4
	}

	#[test]
	fn unnamed_accessor_columns_stop_at_the_stride() {
		let source = |stride| {
			let xml = format!(
				"<source><float_array>1 2 3 4 5 6</float_array><technique_common><accessor \
				 stride='{stride}'/></technique_common></source>"
			);
			parse_float_source(Document::parse(&xml).unwrap().root_element()).unwrap()
		};
		let pairs = source(2);
		assert_eq!(pairs.vec2(1), Some(Vec2::new(3.0, 4.0)));
		assert_eq!(pairs.vec3(0), None);
		assert_eq!(source(usize::MAX).vec2(0), None);
	}

	#[test]
	fn asset_up_axis_and_unit_meter() {
		let geom = r##"
<library_geometries>
  <geometry id="tri-geom">
    <mesh>
      <source id="pos">
        <float_array id="pos-arr" count="9">0 0 0 1 0 0 0 0 2</float_array>
        <technique_common>
          <accessor source="#pos-arr" count="3" stride="3">
            <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
          </accessor>
        </technique_common>
      </source>
      <vertices id="verts"><input semantic="POSITION" source="#pos"/></vertices>
      <triangles count="1"><input semantic="VERTEX" source="#verts" offset="0"/><p>0 1 2</p></triangles>
    </mesh>
  </geometry>
</library_geometries>
<library_visual_scenes>
  <visual_scene id="scene">
    <node id="n"><instance_geometry url="#tri-geom"/></node>
  </visual_scene>
</library_visual_scenes>
<scene><instance_visual_scene url="#scene"/></scene>"##;

		// Z_UP with unit meter=0.5: (0, 0, 2) -> scaled (0, 0, 1) -> rotated (0,
		// 1, 0)
		let z_up = wrap_dae(&format!(
			r#"<asset><unit name="half" meter="0.5"/><up_axis>Z_UP</up_axis></asset>{geom}"#
		));
		let m = parse_mesh(Format::Collada, &z_up, Input::Complete, &Files::default()).unwrap();
		assert_eq!(m.stats.triangles, 1);
		assert!(approx_vec3(m.positions[0], Vec3::ZERO));
		assert!(approx_vec3(m.positions[1], Vec3::new(0.5, 0.0, 0.0)));
		assert!(approx_vec3(m.positions[2], Vec3::new(0.0, 1.0, 0.0)));

		// X_UP with meter=2.0: (1, 0, 0) -> scaled (2, 0, 0) -> rotated (0, 2,
		// 0); (0, 0, 2) -> scaled (0, 0, 4) -> rotated (0, 0, 4)
		let x_up =
			wrap_dae(&format!(r#"<asset><unit meter="2.0"/><up_axis>X_UP</up_axis></asset>{geom}"#));
		let m = parse_mesh(Format::Collada, &x_up, Input::Complete, &Files::default()).unwrap();
		assert!(approx_vec3(m.positions[1], Vec3::new(0.0, 2.0, 0.0)));
		assert!(approx_vec3(m.positions[2], Vec3::new(0.0, 0.0, 4.0)));

		// Y_UP default scale 1.0
		let y_up = wrap_dae(&format!("<asset><up_axis>Y_UP</up_axis></asset>{geom}"));
		let m = parse_mesh(Format::Collada, &y_up, Input::Complete, &Files::default()).unwrap();
		assert!(approx_vec3(m.positions[1], Vec3::new(1.0, 0.0, 0.0)));
		assert!(approx_vec3(m.positions[2], Vec3::new(0.0, 0.0, 2.0)));
	}

	#[test]
	fn geometries_polylist_polygons_lines_and_attributes() {
		let dae = wrap_dae(
			r##"
<library_geometries>
  <geometry id="mesh1">
    <mesh>
      <source id="p">
        <float_array id="p-arr" count="12">
          0 0 0  1 0 0  1 1 0  0 1 0
        </float_array>
        <technique_common>
          <accessor source="#p-arr" count="4" stride="3">
            <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
          </accessor>
        </technique_common>
      </source>
      <source id="n">
        <float_array id="n-arr" count="3">0 0 1</float_array>
        <technique_common>
          <accessor source="#n-arr" count="1" stride="3">
            <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
          </accessor>
        </technique_common>
      </source>
      <source id="uv">
        <float_array id="uv-arr" count="8">0 0 1 0 1 1 0 1</float_array>
        <technique_common>
          <accessor source="#uv-arr" count="4" stride="2">
            <param name="S" type="float"/><param name="T" type="float"/>
          </accessor>
        </technique_common>
      </source>
      <source id="col">
        <float_array id="col-arr" count="16">
          1 0 0 1  0 1 0 1  0 0 1 1  1 1 1 0.5
        </float_array>
        <technique_common>
          <accessor source="#col-arr" count="4" stride="4">
            <param name="R" type="float"/><param name="G" type="float"/>
            <param name="B" type="float"/><param name="A" type="float"/>
          </accessor>
        </technique_common>
      </source>
      <vertices id="v"><input semantic="POSITION" source="#p"/></vertices>
      <polylist count="1">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <input semantic="NORMAL" source="#n" offset="1"/>
        <input semantic="TEXCOORD" source="#uv" offset="2" set="0"/>
        <input semantic="COLOR" source="#col" offset="3"/>
        <vcount>4</vcount>
        <p>0 0 0 0  1 0 1 1  2 0 2 2  3 0 3 3</p>
      </polylist>
      <polygons count="1">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <p>0 1 2 3</p>
      </polygons>
      <lines count="1">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <p>0 2</p>
      </lines>
    </mesh>
  </geometry>
</library_geometries>"##,
		);
		let mesh = parse_mesh(Format::Collada, &dae, Input::Complete, &Files::default()).unwrap();
		// Quad in polylist -> 2 triangles, quad in polygons -> 2 triangles, 1
		// line.
		assert_eq!(mesh.stats.triangles, 4);
		assert_eq!(mesh.stats.faces, 2);
		assert_eq!(mesh.stats.lines, 1);
		assert!(
			mesh
				.parts
				.iter()
				.any(|p| p.primitive == Primitive::Triangles)
		);
		assert!(mesh.parts.iter().any(|p| p.primitive == Primitive::Lines));
		assert!(approx_vec3(mesh.normals[0], Vec3::Z));
		let uvs = mesh.uvs.as_ref().unwrap();
		assert_eq!(uvs[2], Vec2::new(1.0, 1.0));
		let colors = mesh.colors.as_ref().unwrap();
		assert_eq!(colors[0], Rgba8::new(255, 0, 0, 255));
		assert_eq!(colors[1], Rgba8::new(0, 255, 0, 255));
		assert_eq!(colors[2], Rgba8::new(0, 0, 255, 255));
		assert_eq!(colors[3], Rgba8::new(255, 255, 255, 128));
	}

	#[test]
	fn materials_effects_and_external_images_via_files() {
		let dae = wrap_dae(
			r##"
<library_images>
  <image id="albedo-img"><init_from>textures/wood.png</init_from></image>
</library_images>
<library_effects>
  <effect id="phong-fx">
    <profile_COMMON>
      <newparam sid="wood-surf">
        <surface type="2D"><init_from>albedo-img</init_from></surface>
      </newparam>
      <newparam sid="wood-samp">
        <sampler2D>
          <source>wood-surf</source>
          <wrap_s>MIRROR</wrap_s>
          <wrap_t>CLAMP</wrap_t>
        </sampler2D>
      </newparam>
      <technique sid="common">
        <phong>
          <diffuse><texture texture="wood-samp" texcoord="UV0"/></diffuse>
          <specular><color>0.5 0.5 0.5 1</color></specular>
          <emission><color>0.1 0.2 0.3 1</color></emission>
          <shininess><float>64</float></shininess>
          <transparent opaque="A_ONE"><color>0 0 0 0.8</color></transparent>
          <transparency><float>0.5</float></transparency>
        </phong>
      </technique>
    </profile_COMMON>
  </effect>
  <effect id="lambert-fx">
    <profile_COMMON>
      <technique sid="common">
        <lambert>
          <diffuse><color>0.2 0.4 0.6 1</color></diffuse>
        </lambert>
      </technique>
    </profile_COMMON>
  </effect>
  <effect id="const-fx">
    <profile_COMMON>
      <technique sid="common">
        <constant>
          <emission><color>1 0 0 1</color></emission>
        </constant>
      </technique>
    </profile_COMMON>
  </effect>
  <effect id="blinn-fx">
    <profile_COMMON>
      <technique sid="common">
        <blinn>
          <diffuse><color>0.8 0.8 0.2 1</color></diffuse>
          <specular><color>1 1 1 1</color></specular>
          <shininess><float>32</float></shininess>
          <transparent opaque="RGB_ZERO"><color>0.5 0.5 0.5 1</color></transparent>
          <transparency><float>1.0</float></transparency>
        </blinn>
      </technique>
    </profile_COMMON>
  </effect>
</library_effects>
<library_materials>
  <material id="mat-phong" name="Wood"><instance_effect url="#phong-fx"/></material>
  <material id="mat-lambert" name="Matte"><instance_effect url="#lambert-fx"/></material>
  <material id="mat-const" name="Glow"><instance_effect url="#const-fx"/></material>
  <material id="mat-blinn" name="Gloss"><instance_effect url="#blinn-fx"/></material>
</library_materials>
<library_geometries>
  <geometry id="g">
    <mesh>
      <source id="p">
        <float_array id="p-a" count="9">0 0 0 1 0 0 0 1 0</float_array>
        <technique_common><accessor source="#p-a" count="3" stride="3">
          <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
        </accessor></technique_common>
      </source>
      <source id="t">
        <float_array id="t-a" count="6">0 0 1 0 0 1</float_array>
        <technique_common><accessor source="#t-a" count="3" stride="2">
          <param name="S" type="float"/><param name="T" type="float"/>
        </accessor></technique_common>
      </source>
      <vertices id="v"><input semantic="POSITION" source="#p"/></vertices>
      <triangles count="1" material="SymA">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <input semantic="TEXCOORD" source="#t" offset="1"/>
        <p>0 0 1 1 2 2</p>
      </triangles>
      <triangles count="1" material="SymB">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <p>0 1 2</p>
      </triangles>
      <triangles count="1" material="SymC">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <p>0 1 2</p>
      </triangles>
      <triangles count="1" material="SymD">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <p>0 1 2</p>
      </triangles>
    </mesh>
  </geometry>
</library_geometries>
<library_visual_scenes>
  <visual_scene id="vs">
    <node id="root">
      <instance_geometry url="#g">
        <bind_material>
          <technique_common>
            <instance_material symbol="SymA" target="#mat-phong"/>
            <instance_material symbol="SymB" target="#mat-lambert"/>
            <instance_material symbol="SymC" target="#mat-const"/>
            <instance_material symbol="SymD" target="#mat-blinn"/>
          </technique_common>
        </bind_material>
      </instance_geometry>
    </node>
  </visual_scene>
</library_visual_scenes>
<scene><instance_visual_scene url="#vs"/></scene>"##,
		);

		// First parse with empty Files: texture is requested in Mesh::requires.
		let m1 = parse_mesh(Format::Collada, &dae, Input::Complete, &Files::default()).unwrap();
		assert_eq!(m1.requires, vec!["textures/wood.png"]);
		assert_eq!(m1.materials.len(), 4);

		let wood = &m1.materials[0];
		assert_eq!(wood.name, "Wood");
		assert!(wood.defined);
		assert_eq!(wood.specular, Some([0.5, 0.5, 0.5]));
		assert_eq!(wood.emissive, Some([0.1, 0.2, 0.3]));
		assert_eq!(wood.shininess, Some(64.0));
		assert!((wood.opacity - 0.4).abs() < 1e-5);
		let dmap = wood.diffuse_map.as_ref().unwrap();
		assert_eq!(dmap.wrap, [Wrap::Mirror, Wrap::Clamp]);
		assert!(matches!(dmap.source, MapSource::Files(_)));

		let matte = &m1.materials[1];
		assert_eq!(matte.diffuse, Some([0.2, 0.4, 0.6]));
		assert_eq!(matte.specular, Some([0.0; 3]));
		assert!(!matte.unlit);

		let glow = &m1.materials[2];
		assert!(glow.unlit);
		assert_eq!(glow.emissive, Some([1.0, 0.0, 0.0]));

		let gloss = &m1.materials[3];
		assert_eq!(gloss.shininess, Some(32.0));
		assert!((gloss.opacity - 0.5).abs() < 1e-4);

		// Second parse after viewer provides texture bytes in Files.
		let mut files = Files::default();
		files.insert("textures/wood.png", Arc::from(&b"\x89PNG\r\n\x1a\n"[..]));
		let m2 = parse_mesh(Format::Collada, &dae, Input::Complete, &files).unwrap();
		assert!(m2.requires.is_empty());
		let dmap2 = m2.materials[0].diffuse_map.as_ref().unwrap();
		match &dmap2.source {
			MapSource::Encoded { name, bytes } => {
				assert_eq!(name, "textures/wood.png");
				assert_eq!(&**bytes, b"\x89PNG\r\n\x1a\n");
			},
			other => panic!("expected Encoded MapSource, got {other:?}"),
		}
	}

	#[test]
	fn visual_scene_transforms_and_instance_node() {
		let dae = wrap_dae(
			r##"
<library_geometries>
  <geometry id="pt">
    <mesh>
      <source id="p">
        <float_array id="p-a" count="9">1 0 0  2 0 0  1 1 0</float_array>
        <technique_common><accessor source="#p-a" count="3" stride="3">
          <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
        </accessor></technique_common>
      </source>
      <vertices id="v"><input semantic="POSITION" source="#p"/></vertices>
      <triangles count="1"><input semantic="VERTEX" source="#v" offset="0"/><p>0 1 2</p></triangles>
    </mesh>
  </geometry>
</library_geometries>
<library_nodes>
  <node id="reusable">
    <scale>2 1 1</scale>
    <instance_geometry url="#pt"/>
  </node>
</library_nodes>
<library_visual_scenes>
  <visual_scene id="main">
    <node id="parent">
      <translate>10 0 0</translate>
      <rotate>0 0 1 90</rotate>
      <instance_node url="#reusable"/>
      <node id="mat-child">
        <matrix>
          1 0 0 0
          0 1 0 5
          0 0 1 0
          0 0 0 1
        </matrix>
        <instance_geometry url="#pt"/>
      </node>
    </node>
  </visual_scene>
</library_visual_scenes>
<scene><instance_visual_scene url="#main"/></scene>"##,
		);
		let mesh = parse_mesh(Format::Collada, &dae, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.triangles, 2);
		// Instance 1: scale (2,1,1) -> (2,0,0), rotate +90° about Z -> (0,2,0),
		// translate (10,0,0) -> (10,2,0).
		assert!(approx_vec3(mesh.positions[0], Vec3::new(10.0, 2.0, 0.0)));
		// Instance 2: matrix translates (0,5,0) -> (1,5,0), rotate +90° about Z
		// -> (-5,1,0), translate (10,0,0) -> (5,1,0).
		assert!(approx_vec3(mesh.positions[3], Vec3::new(5.0, 1.0, 0.0)));
	}

	#[test]
	fn error_and_adversarial_inputs_never_panic() {
		// Empty input.
		let err = parse_mesh(Format::Collada, b"", Input::Complete, &Files::default()).unwrap_err();
		assert!(matches!(err, Error::Empty));

		// Truncated XML.
		let err = parse_mesh(
			Format::Collada,
			b"<?xml version=\"1.0\"?><COLLADA><library_geometries>",
			Input::Complete,
			&Files::default(),
		)
		.unwrap_err();
		assert!(matches!(err, Error::Truncated));

		// Partial input returns empty Ok mesh.
		let partial = parse_mesh(
			Format::Collada,
			b"<?xml version=\"1.0\"?><COLLADA><library_geometries>",
			Input::Partial,
			&Files::default(),
		)
		.unwrap();
		assert!(partial.is_empty());

		// Wrong root element.
		let err =
			parse_mesh(Format::Collada, b"<svg/>", Input::Complete, &Files::default()).unwrap_err();
		assert!(matches!(err, Error::Malformed(_)));

		// Cyclic instance_node + out-of-bounds indices + huge fake float_array
		// count.
		let cyclic = wrap_dae(
			r##"
<library_geometries>
  <geometry id="g">
    <mesh>
      <source id="p">
        <float_array id="pa" count="999999999">0 0 0 1 0 0 0 1 0</float_array>
        <technique_common><accessor source="#pa" count="3" stride="3">
          <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
        </accessor></technique_common>
      </source>
      <vertices id="v"><input semantic="POSITION" source="#p"/></vertices>
      <triangles count="2">
        <input semantic="VERTEX" source="#v" offset="0"/>
        <p>0 1 2  0 99 -5</p>
      </triangles>
    </mesh>
  </geometry>
</library_geometries>
<library_visual_scenes>
  <visual_scene id="vs">
    <node id="a">
      <scale>0 0 0</scale>
      <rotate>0 0 0 45</rotate>
      <instance_geometry url="#g"/>
      <instance_node url="#b"/>
    </node>
    <node id="b">
      <instance_node url="#a"/>
    </node>
  </visual_scene>
</library_visual_scenes>
<scene><instance_visual_scene url="#vs"/></scene>"##,
		);
		let mesh = parse_mesh(Format::Collada, &cyclic, Input::Complete, &Files::default()).unwrap();
		assert!(mesh.stats.triangles >= 1);
		assert!(mesh.stats.skipped >= 1);
	}

	#[test]
	fn collada_15_image_sampler_and_trifans_tristrips() {
		let dae = br##"<?xml version="1.0" encoding="utf-8"?>
<COLLADA xmlns="http://www.collada.org/2008/03/COLLADASchema" version="1.5.0">
  <library_images>
    <image id="img15"><init_from><ref>tex/brick.png</ref></init_from></image>
  </library_images>
  <library_effects>
    <effect id="fx15">
      <profile_COMMON>
        <newparam sid="samp15">
          <sampler2D><instance_image url="#img15"/></sampler2D>
        </newparam>
        <technique sid="common">
          <lambert><diffuse><texture texture="samp15"/></diffuse></lambert>
        </technique>
      </profile_COMMON>
    </effect>
  </library_effects>
  <library_materials>
    <material id="mat15" name="Brick"><instance_effect url="#fx15"/></material>
  </library_materials>
  <library_geometries>
    <geometry id="g15">
      <mesh>
        <source id="p">
          <float_array id="pa" count="12">0 0 0  1 0 0  1 1 0  0 1 0</float_array>
          <technique_common><accessor source="#pa" count="4" stride="3">
            <param name="X" type="float"/><param name="Y" type="float"/><param name="Z" type="float"/>
          </accessor></technique_common>
        </source>
        <vertices id="v"><input semantic="POSITION" source="#p"/></vertices>
        <trifans count="1" material="mat15">
          <input semantic="VERTEX" source="#v" offset="0"/>
          <p>0 1 2 3</p>
        </trifans>
        <tristrips count="1" material="mat15">
          <input semantic="VERTEX" source="#v" offset="0"/>
          <p>0 1 3 2</p>
        </tristrips>
      </mesh>
    </geometry>
  </library_geometries>
</COLLADA>"##;
		let mesh = parse_mesh(Format::Collada, dae, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.triangles, 4);
		assert_eq!(mesh.requires, vec!["tex/brick.png"]);
		assert!(mesh.materials[0].diffuse_map.is_some());
	}
}
