//! Runtime app icon catalog and Settings › Appearance › App icon gallery.
//!
//! Stencil Minimal is the primary bundled icon
//! (`AppIconStyle::StencilMinimal`); the ten alternates live beside it in
//! `assets/icon/variants/` and can be switched live in Settings on macOS
//! (Dock), iOS (`CFBundleAlternateIcons`), Android (launcher
//! `<activity-alias>`), Windows (`WM_SETICON`), and Linux (`_NET_WM_ICON` /
//! `xdg_toplevel_icon_v1`).

use std::sync::LazyLock;

use stencil_image::{Format, Limits};
use stencil_ui::{
	Document, ImageKey, NodeId, PaintCx, Painted,
	gfx::{self, ImageData, ImageFormat},
};
use stencil_window::AppIconChoice;

use crate::settings::AppIconStyle;

/// Cached mipmapped preview uploads for the Settings gallery, owned by the
/// document body so they are released with the window.
struct PreviewCache([Option<ImageKey>; AppIconStyle::ALL.len()]);

/// Paints one app icon preview into its content box with linear filtering.
struct IconThumb(ImageKey);

impl Painted for IconThumb {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(image) = cx.image(self.0) else {
			return;
		};
		let r = cx.content.raw();
		let side = r.w.min(r.h);
		let x = r.x + (r.w - side) / 2.0;
		let y = r.y + (r.h - side) / 2.0;
		let rect = gfx::Rect::from_origin_size(gfx::Vec2::new(x, y), gfx::Size::new(side, side));
		cx.scene
			.image(rect, gfx::Radii::ZERO, image, 1.0, gfx::Sampling::Linear);
	}
}

/// Decoded RGBA premultiplied preview bitmap shared process-wide so reopening
/// Settings never re-decodes the 11 PNGs.
struct DecodedPreview {
	width:  u32,
	height: u32,
	bytes:  Vec<u8>,
}

/// Returns the desktop runtime PNG (256 px) for `style` (empty for the
/// bundled default so hosts restore their primary bundle icon cleanly).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const fn desktop_png(style: AppIconStyle) -> &'static [u8] {
	match style {
		AppIconStyle::StencilMinimal => &[],
		AppIconStyle::Obsidian => include_bytes!("../../assets/icon/variants/desktop/obsidian.png"),
		AppIconStyle::Paper => include_bytes!("../../assets/icon/variants/desktop/paper.png"),
		AppIconStyle::AuroraIndigo => {
			include_bytes!("../../assets/icon/variants/desktop/aurora-indigo.png")
		},
		AppIconStyle::NebulaCrimson => {
			include_bytes!("../../assets/icon/variants/desktop/nebula-crimson.png")
		},
		AppIconStyle::SolarEmber => {
			include_bytes!("../../assets/icon/variants/desktop/solar-ember.png")
		},
		AppIconStyle::EmeraldBorealis => {
			include_bytes!("../../assets/icon/variants/desktop/emerald-borealis.png")
		},
		AppIconStyle::UltravioletEclipse => {
			include_bytes!("../../assets/icon/variants/desktop/ultraviolet-eclipse.png")
		},
		AppIconStyle::MonochromeCarbon => {
			include_bytes!("../../assets/icon/variants/desktop/monochrome-carbon.png")
		},
		AppIconStyle::GlacierPaper => {
			include_bytes!("../../assets/icon/variants/desktop/glacier-paper.png")
		},
		AppIconStyle::LiquidGlass => {
			include_bytes!("../../assets/icon/variants/desktop/liquid-glass.png")
		},
	}
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
const fn desktop_png(_style: AppIconStyle) -> &'static [u8] {
	&[]
}

/// Returns the 128 px squircle preview PNG used in Settings › Appearance.
pub(crate) const fn preview_png(style: AppIconStyle) -> &'static [u8] {
	match style {
		AppIconStyle::Obsidian => {
			include_bytes!("../../assets/icon/variants/preview/obsidian.png")
		},
		AppIconStyle::Paper => include_bytes!("../../assets/icon/variants/preview/paper.png"),
		AppIconStyle::StencilMinimal => {
			include_bytes!("../../assets/icon/variants/preview/stencil-minimal.png")
		},
		AppIconStyle::AuroraIndigo => {
			include_bytes!("../../assets/icon/variants/preview/aurora-indigo.png")
		},
		AppIconStyle::NebulaCrimson => {
			include_bytes!("../../assets/icon/variants/preview/nebula-crimson.png")
		},
		AppIconStyle::SolarEmber => {
			include_bytes!("../../assets/icon/variants/preview/solar-ember.png")
		},
		AppIconStyle::EmeraldBorealis => {
			include_bytes!("../../assets/icon/variants/preview/emerald-borealis.png")
		},
		AppIconStyle::UltravioletEclipse => {
			include_bytes!("../../assets/icon/variants/preview/ultraviolet-eclipse.png")
		},
		AppIconStyle::MonochromeCarbon => {
			include_bytes!("../../assets/icon/variants/preview/monochrome-carbon.png")
		},
		AppIconStyle::GlacierPaper => {
			include_bytes!("../../assets/icon/variants/preview/glacier-paper.png")
		},
		AppIconStyle::LiquidGlass => {
			include_bytes!("../../assets/icon/variants/preview/liquid-glass.png")
		},
	}
}

/// Converts `style` into the [`AppIconChoice`] handed to
/// `System::set_app_icon` (`None` restores the bundled primary Stencil Minimal
/// icon).
pub(crate) const fn choice(style: AppIconStyle) -> Option<AppIconChoice> {
	match style {
		AppIconStyle::StencilMinimal => None,
		_ => Some(AppIconChoice {
			id:        style.slug(),
			alternate: style.alternate_name(),
			png:       desktop_png(style),
		}),
	}
}

/// Pushes the window's configured app icon to `app.system`.
pub(crate) fn sync(app: &mut super::Tern) {
	if !app.system.app_icon_supported() {
		return;
	}
	app.system
		.set_app_icon(choice(app.session.settings.app_icon));
}

/// Applies the platform's asynchronous completion of an app icon switch (iOS
/// `UIApplication.setAlternateIconName:completionHandler:`).
///
/// When `error` is `Some`, restores `Settings::app_icon`, `System`, and the
/// open Settings picker back to `active` (`None`: primary bundled icon) so
/// rejected switches are never saved as if they succeeded and the user can
/// immediately retry the same tile.
pub(crate) fn finished(app: &mut super::Tern, active: Option<&str>, error: Option<&str>) {
	let actual = AppIconStyle::from_alternate_name(active);
	if let Some(reason) = error {
		tracing::warn!(active, reason, "the platform rejected the app icon switch");
		app.system.reconcile_app_icon(choice(actual));
		if app.session.settings.app_icon != actual {
			app.session.settings.app_icon = actual;
			app.session.save_settings();
		}
		super::prefs::sync_app_icon(app, actual);
		app.render();
	}
}

/// Decodes and caches all Settings preview bitmaps once per process.
fn decoded(index: usize) -> Option<&'static DecodedPreview> {
	static BITMAPS: LazyLock<Vec<Option<DecodedPreview>>> = LazyLock::new(|| {
		AppIconStyle::ALL
			.into_iter()
			.map(|style| {
				let bitmap =
					stencil_image::decode(Format::Png, preview_png(style), Limits::NONE).ok()?;
				let premul = bitmap.premultiply();
				Some(DecodedPreview {
					width:  premul.width,
					height: premul.height,
					bytes:  premul.pixels.into_iter().flat_map(|p| p.0).collect(),
				})
			})
			.collect()
	});
	BITMAPS.get(index)?.as_ref()
}

/// Attaches the Settings preview painter for `style` onto `node`.
pub(crate) fn paint_preview(doc: &mut Document, node: NodeId, style: AppIconStyle) {
	let Some(index) = AppIconStyle::ALL.iter().position(|&s| s == style) else {
		return;
	};
	let owner = doc.body();
	if let Some(key) = doc
		.state::<PreviewCache>(owner)
		.and_then(|cache| cache.0[index])
	{
		doc.set_painted(node, IconThumb(key));
		return;
	}
	let Some(premul) = decoded(index) else {
		return;
	};
	let key = doc.add_mipmapped_image_for(owner, ImageData {
		width:  premul.width,
		height: premul.height,
		format: ImageFormat::Rgba8Premul,
		bytes:  premul.bytes.clone(),
	});
	if let Some(cache) = doc.state_mut::<PreviewCache>(owner) {
		cache.0[index] = Some(key);
	} else {
		let mut slots = [None; AppIconStyle::ALL.len()];
		slots[index] = Some(key);
		doc.set_state(owner, PreviewCache(slots));
	}
	doc.set_painted(node, IconThumb(key));
}
