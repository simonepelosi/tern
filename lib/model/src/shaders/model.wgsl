// 3D models (`Scene::model`): depth-tested triangles lit in eye space (two-
// sided unless the material is one-sided, whose back faces the pipeline
// culls, or this shader when a node frame mirrors), unlit 1 px lines and
// camera-facing square point splats. The output is premultiplied, like
// everything else the renderer blends.
//
// Every vertex hangs from a node (`nodes`: four RGBA32F texels per node,
// the columns of its frame → model space, the last texel's w 0 when the
// node is hidden); hidden nodes' primitives land outside the clip volume.
// Normals take the frame's cofactor matrix times its determinant's sign.
//
// Under the studio (`lighting.y` 0) colors are straight sRGB, lighting runs
// in linear light and the output is sRGB-encoded. Materials shade
// Blinn-Phong, or metallic-roughness (Cook-Torrance GGX, Smith
// height-correlated visibility, Schlick Fresnel, a clear coat lobe and
// Charlie sheen) when `pbr_color.w` is set, under key and fill lights, a
// sky/ground hemisphere for ambient light and a procedural studio
// environment for reflections.
//
// Under VRML (`lighting.y` 1) every lit material follows the VRML97
// lighting equation (ISO/IEC 14772-1 4.14.4) on colors as written: no sRGB
// decode or encode, the result clamped. `lights` (a storage buffer, the
// headlight first when `lighting.z` is 1) are directional, point and spot
// lights whose radius, attenuation and cone are measured in their own
// frames; each material's `lights` mask picks which reach it. Specular
// light has no N·L gate and exponent 0 is allowed. Lines and points ignore
// the material's opacity (Table 4.5).
//
// Fog (`fog_color.w` > 0, Table 4.8) mixes every fragment toward its color
// by the distance to the eye in the fog's frame. Nine maps (`maps`, by slot)
// each have their own texture coordinates (either vertex set through a 2×3
// transform), sampler (wrap), channel and mip chain.

// A light of the state's, in eye space and its own frame.
struct Light {
	// Rows of eye space -> the light's frame (affine).
	frame_x: vec4<f32>,
	frame_y: vec4<f32>,
	frame_z: vec4<f32>,
	// xyz: eye-space unit direction toward a directional light, else its
	// eye-space position; w: kind (0 directional, 1 point, 2 spot).
	place:   vec4<f32>,
	// xyz: position in its frame; w: radius.
	local:   vec4<f32>,
	// xyz: a spot's unit axis in its frame, the way it shines; w: its beam
	// angle.
	axis:    vec4<f32>,
	// rgb: color × intensity; w: a spot's cutoff angle.
	direct:  vec4<f32>,
	// rgb: color × ambient intensity.
	ambient: vec4<f32>,
	// xyz: constant, linear and quadratic attenuation in its frame's units.
	falloff: vec4<f32>,
}

struct View {
	// Model -> clip space.
	clip:      mat4x4<f32>,
	// Model -> eye space (rigid, uniform scale).
	view:      mat4x4<f32>,
	// Diffuse of materials without one, straight sRGB.
	base:      vec4<f32>,
	// Render target size, device px.
	size:      vec2<f32>,
	// Point splat width, device px.
	point:     f32,
	// -1 when `view` mirrors (bitangents flip in eye space), else 1.
	mirror:    f32,
	// x: `lights` in use; y: 1 under VRML, 0 under the studio; z: 1 when
	// the first light is the headlight; w: nodes in `nodes` (0: every node
	// is the model frame).
	lighting:  vec4<f32>,
	// Rows of eye space -> the fog's frame (linear part).
	fog_x:     vec4<f32>,
	fog_y:     vec4<f32>,
	fog_z:     vec4<f32>,
	// rgb: the fog's color; w: its range (0: no fog).
	fog_color: vec4<f32>,
	// x: exponential fog; y: one-sided triangles cull here, per vertex.
	flags:     vec4<f32>,
}

struct MapInfo {
	// u' = dot(row0.xy, uv) + row0.z; w: the vertex coordinates read (0, 1).
	row0:  vec4<f32>,
	// v' = dot(row1.xy, uv) + row1.z; w: channel (-1 color, 0 r, 1 g, 2 b,
	// 3 a, 4 luminance).
	row1:  vec4<f32>,
	// x: the slot has a map; y, z: once-only along u, v (outside 0..=1 the
	// slot shows as without a map).
	flags: vec4<f32>,
}

struct Material {
	// Straight sRGB diffuse (used when params.w > 0.5, else View.base).
	diffuse:   vec4<f32>,
	// Straight sRGB specular color; alpha scales it.
	specular:  vec4<f32>,
	// Straight sRGB emissive color (may exceed 1); alpha scales it.
	emissive:  vec4<f32>,
	// x: shininess, y: opacity, z: unlit, w: has diffuse.
	params:    vec4<f32>,
	// x: vertex colors on, y: one-sided, z: alpha mode (0 auto, 1 opaque,
	// 2 mask, 3 blend), w: mask cutoff.
	options:   vec4<f32>,
	// x: metallic, y: roughness, z: ior, w: specular strength.
	pbr:       vec4<f32>,
	// rgb: dielectric specular color (sRGB); w: metallic-roughness shading.
	pbr_color: vec4<f32>,
	// x: clear coat, y: clear coat roughness, z: transmission, w: sheen
	// roughness.
	layers:    vec4<f32>,
	// rgb: sheen color (sRGB); w: normal map scale along x.
	sheen:     vec4<f32>,
	// x: bump height of the map's full range in units of the vertex
	// coordinates it reads, y: occlusion strength, z: normal map scale
	// along y, w: share of the VRML lights' ambient light reflected.
	scales:    vec4<f32>,
	maps:      array<MapInfo, 9>,
	// Bit i % 32 of word i / 32: light i (after the headlight) reaches it.
	lights:    vec4<u32>,
}

// Map slots, in `Material.maps` order.
const DIFFUSE: u32 = 0u;
const NORMAL: u32 = 1u;
const BUMP: u32 = 2u;
const EMISSIVE: u32 = 3u;
const OCCLUSION: u32 = 4u;
const METALLIC: u32 = 5u;
const ROUGHNESS: u32 = 6u;
const SPECULAR: u32 = 7u;
const OPACITY: u32 = 8u;

// Alpha below which a fragment is discarded: half an 8-bit step.
const ALPHA_CUT: f32 = 0.5 / 255.0;
const PI: f32 = 3.14159265;
const LUMA: vec3<f32> = vec3<f32>(0.2126, 0.7152, 0.0722);

// Bound inside a struct, not as a bare array of structs, which Intel's Haswell
// Metal driver aborts compiling (OCLP Macs). The layout is the same.
struct Lights {
	at: array<Light>,
}

@group(0) @binding(0) var<uniform> u: View;
@group(0) @binding(1) var<storage, read> lights: Lights;
@group(0) @binding(2) var nodes: texture_2d<f32>;
@group(1) @binding(0) var<uniform> mat: Material;
@group(1) @binding(1) var diffuse_map: texture_2d<f32>;
@group(1) @binding(2) var normal_map: texture_2d<f32>;
@group(1) @binding(3) var bump_map: texture_2d<f32>;
@group(1) @binding(4) var emissive_map: texture_2d<f32>;
@group(1) @binding(5) var occlusion_map: texture_2d<f32>;
@group(1) @binding(6) var metallic_map: texture_2d<f32>;
@group(1) @binding(7) var roughness_map: texture_2d<f32>;
@group(1) @binding(8) var specular_map: texture_2d<f32>;
@group(1) @binding(9) var opacity_map: texture_2d<f32>;
@group(1) @binding(10) var diffuse_sampler: sampler;
@group(1) @binding(11) var normal_sampler: sampler;
@group(1) @binding(12) var bump_sampler: sampler;
@group(1) @binding(13) var emissive_sampler: sampler;
@group(1) @binding(14) var occlusion_sampler: sampler;
@group(1) @binding(15) var metallic_sampler: sampler;
@group(1) @binding(16) var roughness_sampler: sampler;
@group(1) @binding(17) var specular_sampler: sampler;
@group(1) @binding(18) var opacity_sampler: sampler;

struct VertexIn {
	@location(0) position: vec3<f32>,
	@location(1) normal:   vec3<f32>,
	@location(2) uv:       vec2<f32>,
	@location(3) uv1:      vec2<f32>,
	@location(4) tangent:  vec4<f32>,
	@location(5) color:    vec4<f32>,
	@location(6) node:     u32,
}

struct VertexOut {
	@builtin(position) position: vec4<f32>,
	@location(0) eye:     vec3<f32>,
	@location(1) normal:  vec3<f32>,
	@location(2) uv:      vec2<f32>,
	@location(3) uv1:     vec2<f32>,
	// xyz eye space; w the bitangent sign (0: no tangent).
	@location(4) tangent: vec4<f32>,
	@location(5) color:   vec4<f32>,
	// -1 when the view or the node frame (not both) mirrors, else 1: which
	// screen winding is the front.
	@location(6) @interpolate(flat) facing: f32,
}

// A vertex in model space through its node's frame.
struct Placed {
	position: vec3<f32>,
	normal:   vec3<f32>,
	tangent:  vec4<f32>,
	// 1, or -1 when the frame mirrors.
	flip:     f32,
	shown:    bool,
}

fn place(v: VertexIn) -> Placed {
	if v.node >= u32(u.lighting.w) {
		return Placed(v.position, v.normal, v.tangent, 1.0, true);
	}
	let at = vec2<i32>(i32((v.node % 256u) * 4u), i32(v.node / 256u));
	let c0 = textureLoad(nodes, at, 0);
	let c1 = textureLoad(nodes, at + vec2<i32>(1, 0), 0);
	let c2 = textureLoad(nodes, at + vec2<i32>(2, 0), 0);
	let c3 = textureLoad(nodes, at + vec2<i32>(3, 0), 0);
	let m = mat3x3<f32>(c0.xyz, c1.xyz, c2.xyz);
	// Cofactors: the inverse transpose times the determinant.
	let cofactor = mat3x3<f32>(cross(c1.xyz, c2.xyz), cross(c2.xyz, c0.xyz), cross(c0.xyz, c1.xyz));
	let flip = select(1.0, -1.0, dot(c0.xyz, cross(c1.xyz, c2.xyz)) < 0.0);
	let n = cofactor * v.normal * flip;
	let normal = select(vec3<f32>(0.0), normalize(n), dot(n, n) > 1e-30);
	let tangent = vec4<f32>(m * v.tangent.xyz, v.tangent.w * flip);
	return Placed(m * v.position + c3.xyz, normal, tangent, flip, c3.w > 0.5);
}

// Where hidden nodes' vertices go: beyond the far plane, clipped.
const HIDDEN: vec4<f32> = vec4<f32>(0.0, 0.0, 2.0, 1.0);

@vertex
fn vs_mesh(v: VertexIn) -> VertexOut {
	let p = place(v);
	var out: VertexOut;
	out.position = select(HIDDEN, u.clip * vec4<f32>(p.position, 1.0), p.shown);
	out.eye = (u.view * vec4<f32>(p.position, 1.0)).xyz;
	out.normal = (u.view * vec4<f32>(p.normal, 0.0)).xyz;
	out.uv = v.uv;
	out.uv1 = v.uv1;
	out.tangent = vec4<f32>((u.view * vec4<f32>(p.tangent.xyz, 0.0)).xyz, p.tangent.w);
	out.color = v.color;
	out.facing = u.mirror * p.flip;
	return out;
}

// One instance per point: a 4-vertex strip square `u.point` device px wide
// around the projected center.
@vertex
fn vs_point(v: VertexIn, @builtin(vertex_index) corner: u32) -> VertexOut {
	let p = place(v);
	let c = vec2<f32>(f32(corner & 1u), f32(corner >> 1u)) * 2.0 - 1.0;
	let center = u.clip * vec4<f32>(p.position, 1.0);
	var out: VertexOut;
	let splat = center + vec4<f32>(c * u.point / max(u.size, vec2<f32>(1.0)) * center.w, 0.0, 0.0);
	out.position = select(HIDDEN, splat, p.shown);
	out.eye = (u.view * vec4<f32>(p.position, 1.0)).xyz;
	out.normal = vec3<f32>(0.0);
	out.uv = v.uv;
	out.uv1 = v.uv1;
	out.tangent = vec4<f32>(0.0);
	out.color = v.color;
	out.facing = u.mirror * p.flip;
	return out;
}

// Screen-space derivatives of both vertex texture coordinate sets.
struct Derivs {
	uv0_x: vec2<f32>,
	uv0_y: vec2<f32>,
	uv1_x: vec2<f32>,
	uv1_y: vec2<f32>,
}

// Where a map samples and its screen-space gradients.
struct Coords {
	uv: vec2<f32>,
	dx: vec2<f32>,
	dy: vec2<f32>,
}

// Call in uniform control flow.
fn derivs(in: VertexOut) -> Derivs {
	return Derivs(dpdx(in.uv), dpdy(in.uv), dpdx(in.uv1), dpdy(in.uv1));
}

// Map `i`'s 2×2 transform applied to `d` (no offset).
fn linear_part(i: u32, d: vec2<f32>) -> vec2<f32> {
	let m = mat.maps[i];
	return vec2<f32>(dot(m.row0.xy, d), dot(m.row1.xy, d));
}

fn coords(i: u32, in: VertexOut, d: Derivs) -> Coords {
	let m = mat.maps[i];
	let second = m.row0.w > 0.5;
	let uv = select(in.uv, in.uv1, second);
	let at = linear_part(i, uv) + vec2<f32>(m.row0.z, m.row1.z);
	let dx = linear_part(i, select(d.uv0_x, d.uv1_x, second));
	let dy = linear_part(i, select(d.uv0_y, d.uv1_y, second));
	return Coords(at, dx, dy);
}

// The straight texel of a map at `c` (black where its alpha is zero).
fn tap(t: texture_2d<f32>, s: sampler, c: Coords) -> vec4<f32> {
	let texel = textureSampleGrad(t, s, c.uv, c.dx, c.dy);
	return select(vec4<f32>(0.0), vec4<f32>(texel.rgb / texel.a, texel.a), texel.a > 0.0);
}

// Whether map `i` covers `uv` (once-only axes end at 0..=1).
fn covers(i: u32, uv: vec2<f32>) -> bool {
	let outside = (uv < vec2<f32>(0.0)) | (uv > vec2<f32>(1.0));
	return !any(outside & (mat.maps[i].flags.yz > vec2<f32>(0.5)));
}

// The channel map `i` reads of straight texel `t` (red without one).
fn channel(i: u32, t: vec4<f32>) -> f32 {
	let c = mat.maps[i].row1.w;
	if c > 3.5 {
		return dot(t.rgb, LUMA);
	}
	if c > 2.5 {
		return t.a;
	}
	if c > 1.5 {
		return t.b;
	}
	if c > 0.5 {
		return t.g;
	}
	return t.r;
}

// A color map's texel: its color, or with a channel a gray of it.
fn color_of(i: u32, t: vec4<f32>) -> vec4<f32> {
	if mat.maps[i].row1.w < -0.5 {
		return t;
	}
	return vec4<f32>(vec3<f32>(channel(i, t)), t.a);
}

fn to_linear(c: vec3<f32>) -> vec3<f32> {
	let s = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
	return select(pow((s + 0.055) / 1.055, vec3<f32>(2.4)), s / 12.92, s <= vec3<f32>(0.04045));
}

// `to_linear` with the curve extended past 1 (HDR emission).
fn to_linear_hdr(c: vec3<f32>) -> vec3<f32> {
	let s = max(c, vec3<f32>(0.0));
	return select(pow((s + 0.055) / 1.055, vec3<f32>(2.4)), s / 12.92, s <= vec3<f32>(0.04045));
}

fn to_srgb(c: vec3<f32>) -> vec3<f32> {
	let l = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
	return select(1.055 * pow(l, vec3<f32>(1.0 / 2.4)) - 0.055, l * 12.92, l <= vec3<f32>(0.0031308));
}

fn vrml() -> bool {
	return u.lighting.y > 0.5;
}

// A color as lighting reads it: linear light under the studio, as written
// under VRML.
fn decode(c: vec3<f32>) -> vec3<f32> {
	if vrml() {
		return c;
	}
	return to_linear(c);
}

// Lit light as the target stores it: sRGB-encoded under the studio, the
// clamped value under VRML.
fn encode(c: vec3<f32>) -> vec3<f32> {
	if vrml() {
		return clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
	}
	return to_srgb(c);
}

// Color maps read as lighting uses them; unmapped fragments see white.
fn color_tap(i: u32, t: texture_2d<f32>, s: sampler, in: VertexOut, d: Derivs) -> vec4<f32> {
	if mat.maps[i].flags.x > 0.5 {
		let c = coords(i, in, d);
		if covers(i, c.uv) {
			let color = color_of(i, tap(t, s, c));
			return vec4<f32>(decode(color.rgb), color.a);
		}
	}
	return vec4<f32>(1.0);
}

// Scalar maps modulate the material by 1 where there is no map.
fn scalar_tap(i: u32, t: texture_2d<f32>, s: sampler, in: VertexOut, d: Derivs) -> f32 {
	if mat.maps[i].flags.x > 0.5 {
		let c = coords(i, in, d);
		if covers(i, c.uv) {
			return channel(i, tap(t, s, c));
		}
	}
	return 1.0;
}

// The specular map modulates either the color (rgb) or strength (a).
fn specular_tap(in: VertexOut, d: Derivs) -> vec4<f32> {
	if mat.maps[SPECULAR].flags.x > 0.5 {
		let c = coords(SPECULAR, in, d);
		if covers(SPECULAR, c.uv) {
			let texel = tap(specular_map, specular_sampler, c);
			if mat.maps[SPECULAR].row1.w < -0.5 {
				return vec4<f32>(decode(texel.rgb), 1.0);
			}
			return vec4<f32>(vec3<f32>(1.0), channel(SPECULAR, texel));
		}
	}
	return vec4<f32>(1.0);
}

fn opaque_alpha() -> bool {
	let mode = mat.options.z;
	return mode > 0.5 && mode < 1.5;
}

fn alpha_input(base: f32, in: VertexOut, d: Derivs) -> f32 {
	if opaque_alpha() {
		return 1.0;
	}
	return base * scalar_tap(OPACITY, opacity_map, opacity_sampler, in, d);
}

// Albedo (decoded) and alpha: diffuse (or base) x vertex color (white when
// the material ignores them) x decoded texel (opaque white without a map)
// x `opacity`.
fn albedo(texel: vec4<f32>, vertex: vec4<f32>, opacity: f32) -> vec4<f32> {
	let d = select(u.base, mat.diffuse, mat.params.w > 0.5);
	var color = vec4<f32>(1.0);
	if mat.options.x > 0.5 {
		color = vec4<f32>(decode(vertex.rgb), vertex.a);
	}
	let rgb = decode(d.rgb) * color.rgb * texel.rgb;
	let a = clamp(d.a * color.a * texel.a * opacity, 0.0, 1.0);
	return vec4<f32>(rgb, a);
}

// `c` (decoded) mixed toward the fog by eye-space point `eye`'s distance
// from the eye in the fog's frame (ISO/IEC 14772-1 Table 4.8).
fn fogged(c: vec3<f32>, eye: vec3<f32>) -> vec3<f32> {
	let range = u.fog_color.w;
	if range <= 0.0 {
		return c;
	}
	let d = length(vec3<f32>(dot(u.fog_x.xyz, eye), dot(u.fog_y.xyz, eye), dot(u.fog_z.xyz, eye)));
	var f = 0.0;
	if d < range {
		if u.flags.x > 0.5 {
			f = exp(-d / (range - d));
		} else {
			f = (range - d) / range;
		}
	}
	return mix(decode(u.fog_color.rgb), c, f);
}

// The alpha a fragment of alpha `a` (screen-space change `width`) shows
// with per the material's alpha mode, discarding what does not show.
// `coverage`: a mask edge feeds alpha to coverage, a band one fragment wide
// around the cutoff, rather than cutting hard.
fn resolve_alpha(a: f32, width: f32, coverage: bool) -> f32 {
	let mode = mat.options.z;
	if opaque_alpha() {
		return 1.0;
	}
	if mode > 1.5 && mode < 2.5 {
		let cutoff = mat.options.w;
		if !coverage {
			if a < cutoff {
				discard;
			}
			return 1.0;
		}
		let soft = clamp((a - cutoff) / max(width, 1e-4) + 0.5, 0.0, 1.0);
		if soft < ALPHA_CUT {
			discard;
		}
		return soft;
	}
	if a < ALPHA_CUT {
		discard;
	}
	return a;
}

// Decoded light `c` at eye-space point `eye`, fogged, encoded and
// premultiplied by `a`.
fn finish(c: vec3<f32>, a: f32, eye: vec3<f32>) -> vec4<f32> {
	return vec4<f32>(encode(fogged(c, eye)) * a, a);
}

// Key light (upper left, in front), dimmer fill (lower right), toward the
// light, eye space.
const KEY: vec3<f32> = vec3<f32>(-0.4558, 0.6838, 0.5698);
const KEY_LIGHT: f32 = 0.8;
const FILL: vec3<f32> = vec3<f32>(0.7493, -0.2043, 0.6299);
const FILL_LIGHT: f32 = 0.3;
const SKY: f32 = 0.24;
const GROUND: f32 = 0.1;
// The studio reflections show: a dark floor, a bright horizon band fading
// to a dimmer zenith.
const ENV_FLOOR: f32 = 0.05;
const ENV_HORIZON: f32 = 0.8;
const ENV_ZENITH: f32 = 0.45;
// Light assumed behind a transmissive surface, tinting it.
const BEHIND: f32 = 0.8;

// Ambient light reaching a surface facing `n`.
fn hemisphere(n: vec3<f32>) -> f32 {
	return mix(GROUND, SKY, n.y * 0.5 + 0.5);
}

// Light arriving at a point.
struct Incoming {
	// Unit direction toward the light.
	l:       vec3<f32>,
	// Direct light arriving.
	direct:  vec3<f32>,
	// Ambient light it adds.
	ambient: vec3<f32>,
}

// The studio's key (`i` 0) or fill light.
fn studio_light(i: u32) -> Incoming {
	let key = i == 0u;
	return Incoming(select(FILL, KEY, key), vec3<f32>(select(FILL_LIGHT, KEY_LIGHT, key)), vec3<f32>(0.0));
}

// Whether VRML light `i` (of `lights`) reaches the material: the headlight
// always does, the rest per its mask.
fn reaches(i: u32) -> bool {
	let head = u32(u.lighting.z > 0.5);
	if i < head {
		return true;
	}
	let j = i - head;
	return ((mat.lights[j / 32u] >> (j % 32u)) & 1u) != 0u;
}

// VRML light `i` reaching eye-space point `p`: attenuation, radius and
// cone measured in the light's frame (ISO/IEC 14772-1 4.14.4, Table 4.7).
fn vrml_light(i: u32, p: vec3<f32>) -> Incoming {
	let light = lights.at[i];
	if light.place.w < 0.5 {
		return Incoming(light.place.xyz, light.direct.rgb, light.ambient.rgb);
	}
	let to = light.place.xyz - p;
	let l = select(vec3<f32>(0.0, 0.0, 1.0), normalize(to), dot(to, to) > 1e-12);
	let q = vec4<f32>(p, 1.0);
	let at = vec3<f32>(dot(light.frame_x, q), dot(light.frame_y, q), dot(light.frame_z, q));
	let rel = light.local.xyz - at;
	let d = length(rel);
	let c = light.falloff.xyz;
	var k = select(0.0, 1.0 / max(c.x + c.y * d + c.z * d * d, 1.0), d <= light.local.w);
	if light.place.w > 1.5 {
		// Full within the beam, fading linearly in angle to none at the cutoff.
		let toward = select(vec3<f32>(0.0, 0.0, 1.0), rel / d, d > 1e-6);
		let angle = acos(clamp(dot(-toward, light.axis.xyz), -1.0, 1.0));
		let beam = light.axis.w;
		let cutoff = light.direct.w;
		if angle >= cutoff {
			k = 0.0;
		} else if angle > beam {
			k *= (angle - cutoff) / (beam - cutoff);
		}
	}
	return Incoming(l, light.direct.rgb * k, light.ambient.rgb * k);
}

// The studio's light from direction `d`, blurred by `roughness` toward the
// hemisphere's.
fn environment(d: vec3<f32>, roughness: f32) -> f32 {
	let w = 0.1 + roughness;
	let sky = mix(ENV_HORIZON, ENV_ZENITH, clamp(d.y, 0.0, 1.0));
	let sharp = mix(ENV_FLOOR, sky, smoothstep(-w, w, d.y));
	return mix(sharp, hemisphere(d), roughness * roughness);
}

// GGX normal distribution (`a2`: roughness⁴).
fn ggx(nh: f32, a2: f32) -> f32 {
	let d = nh * nh * (a2 - 1.0) + 1.0;
	return a2 / (PI * d * d);
}

// Height-correlated Smith visibility for GGX.
fn smith(nl: f32, nv: f32, a2: f32) -> f32 {
	let v = nl * sqrt(nv * nv * (1.0 - a2) + a2);
	let l = nv * sqrt(nl * nl * (1.0 - a2) + a2);
	return 0.5 / max(v + l, 1e-6);
}

fn schlick(f0: vec3<f32>, f90: vec3<f32>, c: f32) -> vec3<f32> {
	return f0 + (f90 - f0) * pow(1.0 - clamp(c, 0.0, 1.0), 5.0);
}

// Charlie sheen distribution.
fn charlie(nh: f32, roughness: f32) -> f32 {
	let inv = 1.0 / max(roughness * roughness, 1e-3);
	let sin2 = max(1.0 - nh * nh, 0.0);
	return (2.0 + inv) * pow(sin2, inv * 0.5) / (2.0 * PI);
}

// Neubelt's sheen visibility.
fn neubelt(nl: f32, nv: f32) -> f32 {
	return 1.0 / max(4.0 * (nl + nv - nl * nv), 1e-4);
}

// Split-sum environment BRDF (scale and bias of F0), analytic fit.
fn env_brdf(nv: f32, roughness: f32) -> vec2<f32> {
	let c0 = vec4<f32>(-1.0, -0.0275, -0.572, 0.022);
	let c1 = vec4<f32>(1.0, 0.0425, 1.04, -0.04);
	let r = roughness * c0 + c1;
	let a004 = min(r.x * r.x, exp2(-9.28 * nv)) * r.x + r.y;
	return vec2<f32>(-1.04, 1.04) * a004 + r.zw;
}

// What the texture taps give the lighting.
struct Taps {
	occlusion: f32,
	metallic:  f32,
	roughness: f32,
	// rgb: decoded specular color, a: specular strength.
	specular:  vec4<f32>,
}

// Metallic-roughness light leaving a point toward `v` under the studio (rgb,
// linear) and the fraction of what is behind showing through (a). `n` the
// shaded normal, `ng` the surface's own (the clear coat's).
fn shade_pbr(n: vec3<f32>, ng: vec3<f32>, v: vec3<f32>, base: vec3<f32>, t: Taps) -> vec4<f32> {
	let metallic = clamp(mat.pbr.x * t.metallic, 0.0, 1.0);
	let roughness = clamp(mat.pbr.y * t.roughness, 0.03, 1.0);
	let a2 = pow(roughness, 4.0);
	let ior = max(mat.pbr.z, 1.0);
	let f0_ior = pow((ior - 1.0) / (ior + 1.0), 2.0);
	let strength = max(mat.pbr.w * t.specular.a, 0.0);
	let tint = to_linear(mat.pbr_color.rgb) * t.specular.rgb;
	let f0_d = min(vec3<f32>(f0_ior) * tint, vec3<f32>(1.0)) * strength;
	let f90_d = vec3<f32>(strength);
	let f0 = mix(f0_d, base, metallic);
	let f90 = mix(f90_d, vec3<f32>(1.0), metallic);
	let transmission = clamp(mat.layers.z, 0.0, 1.0) * (1.0 - metallic);
	let c_diff = base * (1.0 - metallic) * (1.0 - transmission);
	let sheen = to_linear(mat.sheen.rgb);
	let sheen_rough = clamp(mat.layers.w, 0.07, 1.0);
	// Light the sheen takes from the layer below (its mean albedo, roughly).
	let sheen_scale = 1.0 - max(sheen.r, max(sheen.g, sheen.b)) * 0.157;
	let coat = clamp(mat.layers.x, 0.0, 1.0);
	let coat_rough = clamp(mat.layers.y, 0.03, 1.0);
	let coat_a2 = pow(coat_rough, 4.0);
	let nv = max(dot(n, v), 1e-4);
	let gv = max(dot(ng, v), 1e-4);
	let below = 1.0 - coat * schlick(vec3<f32>(0.04), vec3<f32>(1.0), gv).x;
	var light = vec3<f32>(0.0);
	var i = 0u;
	while (i < 2u) {
		let arrival = studio_light(i);
		let l = arrival.l;
		let direct = arrival.direct;
		let h = normalize(l + v);
		let vh = max(dot(v, h), 0.0);
		let nl = dot(n, l);
		if nl > 0.0 {
			let nh = max(dot(n, h), 0.0);
			let f = schlick(f0, f90, vh);
			let spec = f * (ggx(nh, a2) * smith(nl, nv, a2) * PI);
			let diffuse = c_diff * (vec3<f32>(1.0) - schlick(f0_d, f90_d, vh));
			let sheen_l = sheen * (charlie(nh, sheen_rough) * neubelt(nl, nv) * PI);
			light += direct * nl * ((diffuse + spec) * sheen_scale + sheen_l) * below;
		}
		let gl = dot(ng, l);
		if coat > 0.0 && gl > 0.0 {
			let gh = max(dot(ng, h), 0.0);
			let fc = schlick(vec3<f32>(0.04), vec3<f32>(1.0), vh).x;
			let coat_spec = fc * ggx(gh, coat_a2) * smith(gl, gv, coat_a2) * PI;
			light += direct * (gl * coat * coat_spec);
		}
		i += 1u;
	}
	let ab = env_brdf(nv, roughness);
	let hemi = vec3<f32>(hemisphere(n));
	let spec_amb = environment(reflect(-v, n), roughness) * (f0 * ab.x + f90 * ab.y);
	let diff_amb = c_diff * hemi * (vec3<f32>(1.0) - (f0_d * ab.x + f90_d * ab.y));
	let sheen_amb = sheen * hemi * (1.0 - 0.5 * sheen_rough) * 0.25;
	let cab = env_brdf(gv, coat_rough);
	let coat_amb = coat * environment(reflect(-v, ng), coat_rough) * (0.04 * cab.x + cab.y);
	light += t.occlusion * (((diff_amb + spec_amb) * sheen_scale + sheen_amb) * below + coat_amb);
	// Transmission: the background shows through by the base color's
	// luminance; the rest of its tint is added as light from behind.
	let lum = dot(base, LUMA);
	light += transmission * base * (1.0 - lum) * BEHIND * below;
	return vec4<f32>(light, transmission * lum);
}

// A lit triangle fragment. `front`: the triangle faces the eye per the
// pipeline's winding.
fn shade(in: VertexOut, front: bool, coverage: bool) -> vec4<f32> {
	// Capture derivatives before alpha resolution; taps use explicit gradients.
	let dpx = dpdx(in.eye);
	let dpy = dpdy(in.eye);
	let d = derivs(in);
	let diffuse_t = color_tap(DIFFUSE, diffuse_map, diffuse_sampler, in, d);
	let base = albedo(diffuse_t, in.color, mat.params.y);
	let alpha_in = alpha_input(base.a, in, d);
	var alpha_width = 0.0;
	if coverage && mat.options.z > 1.5 && mat.options.z < 2.5 {
		alpha_width = fwidth(alpha_in);
	}

	// The fronts of this triangle's node wind as `facing` says.
	let fronted = front == (in.facing > 0.0);
	if u.flags.y > 0.5 && mat.options.y > 0.5 && !fronted {
		discard;
	}
	let alpha = resolve_alpha(alpha_in, alpha_width, coverage);
	if mat.params.z > 0.5 {
		return finish(base.rgb, alpha, in.eye);
	}
	let to_eye = select(vec3<f32>(0.0, 0.0, 1.0), normalize(-in.eye), dot(in.eye, in.eye) > 1e-20);
	// The face's outward side: toward the eye on its front.
	let face = cross(dpx, dpy);
	let toward = select(face, -face, dot(face, to_eye) < 0.0);
	var n0 = in.normal;
	// A normal the vertices carry has a side; the face's has its winding's.
	var authored = true;
	if dot(n0, n0) < 1e-12 {
		// A mirroring view's (or node frame's) fronts wind clockwise on
		// screen.
		n0 = select(-toward, toward, fronted);
		authored = false;
	}
	if dot(n0, n0) < 1e-24 {
		n0 = to_eye;
	}
	n0 = normalize(n0);
	// Two-sided (or sideless): the side facing the eye is lit, its whole
	// tangent frame turned over. One-sided triangles show their front only
	// and keep their normals as authored.
	var side = 1.0;
	if (!authored || mat.options.y < 0.5) && dot(n0, to_eye) < 0.0 {
		side = -1.0;
	}
	var n = n0;
	if mat.maps[NORMAL].flags.x > 0.5 {
		let normal_c = coords(NORMAL, in, d);
		if covers(NORMAL, normal_c.uv) {
			let normal_t = tap(normal_map, normal_sampler, normal_c);
			let m = mat.maps[NORMAL];
			let xy = (normal_t.xy * 2.0 - 1.0) * vec2<f32>(mat.sheen.w, mat.scales.z);
			let z = normal_t.z * 2.0 - 1.0;
			// The image's right and up in the map's vertex coordinates (its
			// transform's 2×2 inverted, the image's rows running down).
			let det = m.row0.x * m.row1.y - m.row0.y * m.row1.x;
			var right = vec2<f32>(1.0, 0.0);
			var up = vec2<f32>(0.0, 1.0);
			if abs(det) > 1e-12 {
				right = normalize(vec2<f32>(m.row1.y, -m.row1.x) / det);
				up = normalize(vec2<f32>(m.row0.y, -m.row0.x) / det);
			}
			let along = right * xy.x + up * xy.y;
			// Surface directions of +u and +v of those coordinates.
			var t = vec3<f32>(0.0);
			var b = vec3<f32>(0.0);
			let given = in.tangent.xyz - n0 * dot(n0, in.tangent.xyz);
			if abs(in.tangent.w) > 0.5 && dot(given, given) > 1e-12 {
				t = normalize(given);
				b = cross(n0, t) * sign(in.tangent.w) * u.mirror;
			} else {
				// The cotangent frame of the coordinates' screen derivatives.
				let second = m.row0.w > 0.5;
				let duv_x = select(d.uv0_x, d.uv1_x, second);
				let duv_y = select(d.uv0_y, d.uv1_y, second);
				let px = cross(dpy, n0);
				let py = cross(n0, dpx);
				t = px * duv_x.x + py * duv_y.x;
				b = px * duv_x.y + py * duv_y.y;
				let scale = max(dot(t, t), dot(b, b));
				if scale > 1e-30 {
					let k = select(1.0, -1.0, dot(n0, face) < 0.0) * inverseSqrt(scale);
					t *= k;
					b *= k;
				}
			}
			let perturbed = t * along.x + b * along.y + n0 * z;
			if dot(perturbed, perturbed) > 1e-12 {
				n = normalize(perturbed);
			}
		}
	}
	n *= side;
	let ng = n0 * side;
	if mat.maps[BUMP].flags.x > 0.5 {
		let bump_c = coords(BUMP, in, d);
		if covers(BUMP, bump_c.uv) {
			let h0 = channel(BUMP, tap(bump_map, bump_sampler, bump_c));
			let bump_x = Coords(bump_c.uv + bump_c.dx, bump_c.dx, bump_c.dy);
			let bump_y = Coords(bump_c.uv + bump_c.dy, bump_c.dx, bump_c.dy);
			let hx = channel(BUMP, tap(bump_map, bump_sampler, bump_x));
			let hy = channel(BUMP, tap(bump_map, bump_sampler, bump_y));
			// Heights in the coordinates' units, scaled to eye space by how
			// much surface a unit of them covers here.
			let second = mat.maps[BUMP].row0.w > 0.5;
			let duv_x = select(d.uv0_x, d.uv1_x, second);
			let duv_y = select(d.uv0_y, d.uv1_y, second);
			let uv_area = abs(duv_x.x * duv_y.y - duv_x.y * duv_y.x);
			let units = sqrt(length(face) / max(uv_area, 1e-20));
			let k = mat.scales.x * units * side;
			let r1 = cross(dpy, n);
			let r2 = cross(n, dpx);
			let det = dot(dpx, r1);
			let grad = sign(det) * ((hx - h0) * k * r1 + (hy - h0) * k * r2);
			let bumped = abs(det) * n - grad;
			if uv_area > 1e-20 && dot(bumped, bumped) > 1e-30 {
				n = normalize(bumped);
			}
		}
	}
	let occlusion_t = scalar_tap(OCCLUSION, occlusion_map, occlusion_sampler, in, d);
	let occlusion = 1.0 + mat.scales.y * (occlusion_t - 1.0);
	let emission = select(to_linear_hdr(mat.emissive.rgb), mat.emissive.rgb, vrml());
	let emissive_t = color_tap(EMISSIVE, emissive_map, emissive_sampler, in, d);
	let emissive = emission * clamp(mat.emissive.a, 0.0, 1.0) * emissive_t.rgb;
	let specular_t = specular_tap(in, d);
	let spec_map = specular_t.rgb * specular_t.a;
	let spec_color = decode(mat.specular.rgb) * clamp(mat.specular.a, 0.0, 1.0) * spec_map;
	if vrml() {
		// ISO/IEC 14772-1 4.14.4: per light, ambient Iia·OD·Oa, diffuse
		// Ii·OD·(N·L) and specular Ii·OS·(N·H)^exponent (no N·L gate,
		// exponent 0 allowed), times its color, attenuation and spot factor.
		let exponent = max(mat.params.x, 0.0);
		var light = emissive;
		var i = 0u;
		while (i < u32(u.lighting.x)) {
			if !reaches(i) {
				i += 1u;
				continue;
			}
			let arrival = vrml_light(i, in.eye);
			let nl = max(dot(n, arrival.l), 0.0);
			let h = arrival.l + to_eye;
			let nh = select(0.0, max(dot(n, normalize(h)), 0.0), dot(h, h) > 1e-12);
			let highlight = select(pow(nh, exponent), 1.0, exponent <= 0.0);
			let ambient = arrival.ambient * base.rgb * mat.scales.w * occlusion;
			light += ambient + arrival.direct * (base.rgb * nl + spec_color * highlight);
			i += 1u;
		}
		return finish(light, alpha, in.eye);
	}
	if mat.pbr_color.w > 0.5 {
		let metallic_t = scalar_tap(METALLIC, metallic_map, metallic_sampler, in, d);
		let roughness_t = scalar_tap(ROUGHNESS, roughness_map, roughness_sampler, in, d);
		let taps = Taps(occlusion, metallic_t, roughness_t, specular_t);
		let lit = shade_pbr(n, ng, to_eye, base.rgb, taps);
		let light = fogged(lit.rgb + emissive, in.eye);
		if lit.a > 0.0 {
			// Light added over what shows through, which dims by the
			// transmitted share of the coverage.
			return vec4<f32>(to_srgb(light * alpha), alpha * (1.0 - lit.a));
		}
		return vec4<f32>(to_srgb(light) * alpha, alpha);
	}
	let shininess = max(mat.params.x, 1.0);
	var diffuse = vec3<f32>(0.0);
	var highlight = vec3<f32>(0.0);
	var i = 0u;
	while (i < 2u) {
		let arrival = studio_light(i);
		let nl = dot(n, arrival.l);
		if nl > 0.0 {
			diffuse += arrival.direct * nl;
			let nh = max(dot(n, normalize(arrival.l + to_eye)), 0.0);
			highlight += arrival.direct * pow(nh, shininess);
		}
		i += 1u;
	}
	let ambient = vec3<f32>(hemisphere(n)) * occlusion;
	let light = base.rgb * (ambient + diffuse) + spec_color * highlight + emissive;
	return finish(light, alpha, in.eye);
}

@fragment
fn fs_lit(in: VertexOut, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
	return shade(in, front, false);
}

// Masked parts under MSAA: alpha to coverage anti-aliases the cutoff.
@fragment
fn fs_lit_coverage(in: VertexOut, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
	return shade(in, front, true);
}

// Lines and points: albedo (diffuse map, opacity map, vertex colors) as is.
@fragment
fn fs_unlit(in: VertexOut) -> @location(0) vec4<f32> {
	let d = derivs(in);
	let diffuse_t = color_tap(DIFFUSE, diffuse_map, diffuse_sampler, in, d);
	// VRML lines and points take no transparency (Table 4.5).
	let base = albedo(diffuse_t, in.color, select(mat.params.y, 1.0, vrml()));
	let alpha = resolve_alpha(alpha_input(base.a, in, d), 0.0, false);
	return finish(base.rgb, alpha, in.eye);
}
