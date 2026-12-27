//! Making an opaque frame opaque ([`Seal`]) in a swapchain that composites
//! with alpha: the surface presents some opaque windows through one
//! (`surface`), and [`SurfaceConfig::opaque`](crate::gpu::types::SurfaceConfig)
//! promises that what a frame left in the drawable's alpha does not show.

use windows::Win32::{
	Foundation::E_FAIL,
	Graphics::{
		Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
		Direct3D11::{
			D3D11_BLEND_DESC, D3D11_COLOR_WRITE_ENABLE_ALPHA, D3D11_RENDER_TARGET_BLEND_DESC,
			D3D11_VIEWPORT, ID3D11BlendState, ID3D11PixelShader, ID3D11VertexShader,
		},
	},
};

use super::{context::Immediate, device::Shared, fxc, resources::Texture};

/// One triangle over the whole target, writing 1.
const HLSL: &str = "
float4 vs(uint id : SV_VertexID) : SV_Position {
	float2 uv = float2((id << 1) & 2, id & 2);
	return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps() : SV_Target { return 1; }
";

/// The state of a draw that sets a target's alpha to 1 and keeps its color.
#[derive(Debug)]
pub(super) struct Seal {
	vertex: ID3D11VertexShader,
	pixel:  ID3D11PixelShader,
	/// Writes the alpha channel only.
	blend:  ID3D11BlendState,
}

impl Seal {
	pub(super) fn new(shared: &Shared) -> windows::core::Result<Self> {
		let compile = |entry, profile| {
			fxc::compile(HLSL, entry, profile)
				.map_err(|error| windows::core::Error::new(E_FAIL, error))
		};
		let (vs, ps) = (compile("vs", "vs_5_0")?, compile("ps", "ps_5_0")?);
		let mut desc = D3D11_BLEND_DESC::default();
		desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
			RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALPHA.0 as u8,
			..Default::default()
		};
		let (mut vertex, mut pixel, mut blend) = (None, None, None);
		// SAFETY: complete bytecode and description, valid out slots.
		unsafe {
			shared
				.device
				.CreateVertexShader(&vs, None, Some(&mut vertex))?;
			shared
				.device
				.CreatePixelShader(&ps, None, Some(&mut pixel))?;
			shared.device.CreateBlendState(&desc, Some(&mut blend))?;
		}
		let missing = || windows::core::Error::from_hresult(E_FAIL);
		Ok(Self {
			vertex: vertex.ok_or_else(missing)?,
			pixel:  pixel.ok_or_else(missing)?,
			blend:  blend.ok_or_else(missing)?,
		})
	}

	/// Sets the alpha of all of `target`, a drawable about to be presented,
	/// to 1. Leaves the context cleared.
	pub(super) fn draw(&self, immediate: &mut Immediate, target: &Texture) {
		let inner = &target.0;
		let viewport = D3D11_VIEWPORT {
			Width: inner.size[0] as f32,
			Height: inner.size[1] as f32,
			MaxDepth: 1.0,
			..Default::default()
		};
		// Default rasterizer, depth and input state, whatever the last pass
		// left.
		immediate.clear_state();
		let context = &immediate.context;
		// SAFETY: the caller holds the immediate-context lock; live objects of
		// the target's device.
		unsafe {
			context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
			context.VSSetShader(&self.vertex, None);
			context.PSSetShader(&self.pixel, None);
			context.OMSetRenderTargets(Some(std::slice::from_ref(&inner.rtv)), None);
			context.OMSetBlendState(Some(&self.blend), None, u32::MAX);
			context.RSSetViewports(Some(&[viewport]));
			context.Draw(3, 0);
		}
		immediate.clear_state();
	}
}
