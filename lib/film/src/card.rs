//! Title art stays in the renderer: shape each label once in a real document,
//! then animate its leased texture with the same lens as application layers.

use std::fs;

use stencil_color::{Rgba, Rgba8};
use stencil_gfx::{self as gfx, Rect};
use stencil_ui::{Document, Tag};

use crate::{
	model::{Card, Ease},
	render::{Camera, Plane, Stage},
};

pub(crate) struct Titles {
	_ink:     Vec<gfx::ImageLease>,
	name:     Plane,
	icon:     Option<Plane>,
	subtitle: Option<Plane>,
	claims:   Vec<[Plane; 2]>,
	install:  Option<Plane>,
}

impl Titles {
	pub fn new(
		gpu: &gfx::Gpu,
		renderer: &mut gfx::Renderer,
		title: &str,
		subtitle: Option<&str>,
		card: Option<&Card>,
		scale: f32,
	) -> Result<Self, String> {
		let mut doc = Document::new();
		doc.fonts
			.add_face_data("Geist", stencil_fonts_geist::GEIST.as_slice(), (100., 900.), false)
			.map_err(|e| e.to_string())?;
		if card.is_some_and(|c| c.install.is_some()) {
			doc.fonts
				.add_face_data(
					"Ioskeley Mono Term",
					stencil_fonts_geist::IOSKELEY_MONO.as_slice(),
					(400., 400.),
					false,
				)
				.map_err(|e| e.to_string())?;
		}
		doc.set_viewport(1600., 400., scale);
		let errors=doc.add_sheet("film-title.css",r#"
			body { color-scheme: dark; --t1: light-dark(black,white); --t2: light-dark(#525252,#a3a3a3); --t3: light-dark(#666,#888); }
			.label { position:absolute; left:0; top:0; padding: 8px; white-space: pre; font: 600 36px/1.3 Geist; color: var(--t1); }
			.name { font-size: 92px; font-weight: 600; }
			.subtitle { font-weight: 400; color: var(--t2); }
			.install { font: 400 19px/1.4 'Ioskeley Mono Term',monospace; color: var(--t3); }
		"#);
		if !errors.is_empty() {
			return Err(format!("film title CSS: {errors:?}"));
		}
		let mut label = |text: &str, class: &str| {
			let node = doc.create(Tag::Div);
			doc.add_class(node, "label");
			doc.add_class(node, class);
			doc.append_text(node, text);
			doc.append(doc.body(), node);
			doc.capture_subtree(node)
		};
		let name = label(title, "name");
		let subtitle = subtitle.map(|s| label(s, "subtitle"));
		let claims: Vec<_> = card
			.into_iter()
			.flat_map(|c| &c.claims)
			.map(|c| [label(&c.who, "word"), label(&c.what, "word")])
			.collect();
		let install = card
			.and_then(|c| c.install.as_ref())
			.map(|i| label(&i.text, "install"));
		doc.update(0.);
		doc.scene(gpu, renderer);
		let mut ink = Vec::new();
		let mut plate = |snap: stencil_ui::snapshot::Snapshot| -> Result<Plane, String> {
			let lease = snap
				.lease()
				.ok_or_else(|| format!("could not capture title: {:?}", snap.status()))?;
			let rect = snap.info().unwrap().viewport_bounds;
			let plane = Plane::new(lease.id(), rect);
			ink.push(lease);
			Ok(plane)
		};
		let mut name = plate(name)?;
		let mut subtitle = subtitle.map(&mut plate).transpose()?;
		let mut install = install.map(&mut plate).transpose()?;
		let mut words = Vec::new();
		for [a, b] in claims {
			words.push([plate(a)?, plate(b)?]);
		}
		let mut icon = None;
		if let Some(path) = card.and_then(|c| c.icon.as_ref()) {
			let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
			let svg = stencil_media::Svg::parse(&data, None).map_err(|e| e.to_string())?;
			let mut scene = gfx::Scene::new(Rgba8::TRANSPARENT);
			let rect = Rect::new(0., 0., 112., 112.);
			svg.drawing()
				.draw(&mut scene, rect, &stencil_media::Look::default());
			let (_, glyphs) = doc.frame(gpu, renderer);
			let image = renderer
				.prepare_image(
					gpu,
					&scene,
					glyphs,
					[(112. * scale).round() as u32; 2],
					scale,
					Rgba::TRANSPARENT,
				)
				.and_then(|i| renderer.adopt_image(gpu, i))
				.ok_or("could not render title artwork")?;
			icon = Some(Plane::new(image.id(), rect));
			ink.push(image);
		}
		let extra = if icon.is_some() { 142. } else { 0. };
		let y = if card.is_some() {
			292.
		} else if subtitle.is_some() {
			304.
		} else {
			360.
		};
		name.rect.x = 640. + extra / 2. - name.rect.w / 2.;
		name.rect.y = y - name.rect.h / 2.;
		if let Some(tile) = &mut icon {
			tile.rect.x = name.rect.x - extra + 8.;
			tile.rect.y = y - tile.rect.h / 2.;
		}
		if let Some(line) = &mut subtitle {
			line.rect.x = 640. - line.rect.w / 2.;
			line.rect.y = 414. - line.rect.h / 2.;
		}
		if let Some(line) = &mut install {
			line.rect.x = 640. - line.rect.w / 2.;
			line.rect.y = 492. - line.rect.h / 2.;
		}
		Ok(Self { _ink: ink, name, icon, subtitle, claims: words, install })
	}

	/// The exact projected mark without its entrance, text or optical effects.
	pub fn icon_stage(
		&self,
		size: [u32; 2],
		card: &Card,
		morph: &crate::model::Morph,
	) -> (Stage, u32) {
		let mut stage = self.stage(size, Some(card), card.from);
		let icon = self.icon.as_ref().expect("morph validated with an icon");
		let bottom = icon.rect.y + morph.icon_height.unwrap_or(icon.rect.h);
		let edge = size[1] as f32 * 0.5 + (bottom - stage.camera.look[1]) * stage.camera.zoom;
		stage.planes.clear();
		stage.planes.push(icon.clone());
		(stage, edge.round() as u32)
	}

	pub fn stage(&self, size: [u32; 2], card: Option<&Card>, at: f64) -> Stage {
		let progress = |t: f64| Ease::Inout.at(t.clamp(0., 1.) as f32);
		let (enter, blur) = card.map_or((1., 0.), |c| {
			if let Some(morph) = &c.morph {
				// Let the silhouette clear the wordmark before bringing the title
				// in.
				let phase = ((at - c.from) / (morph.settle - c.from)) as f32;
				(
					progress(f64::from((phase - 0.62) / 0.44)),
					12. * (1. - Ease::Out.at((phase - 0.62) / 0.45)),
				)
			} else {
				let t = Ease::Out.at((at - c.from) as f32);
				(t, 24. * (1. - t))
			}
		});
		let mut planes = vec![self.name.clone()];
		planes.extend(self.icon.iter().cloned());
		for p in &mut planes {
			p.opacity = enter;
			p.soften = blur;
		}
		if let Some(mut hinge) = self.subtitle.clone() {
			if let Some(card) = card {
				hinge.opacity = progress((at - card.claims[0].beat + 0.4) / 0.8);
				for (i, pair) in self.claims.iter().enumerate() {
					for (k, word) in pair.iter().enumerate() {
						let turn = |beat: f64| progress((at - beat + 0.4 - k as f64 * 0.16) / 0.8);
						let phase = turn(card.claims[i].beat) - 1.
							+ card.claims.get(i + 1).map_or(0., |c| turn(c.beat));
						if phase.abs() >= 1. {
							continue;
						}
						let (up, front) = (phase * std::f32::consts::FRAC_PI_2).sin_cos();
						let mut p = word.clone();
						p.rect.x = if k == 0 {
							hinge.rect.x - p.rect.w + 7.
						} else {
							hinge.rect.x + hinge.rect.w - 7.
						};
						p.rect.y = 414. - p.rect.h * (up + front) / 2.;
						p.rect.h *= front.max(0.02);
						p.opacity = front.max(0.).powf(1.3);
						p.soften = 5. * (1. - front);
						planes.push(p);
					}
				}
				if let (Some(mut line), Some(cmd)) = (self.install.clone(), &card.install) {
					line.reveal = progress((at - cmd.beat) / 1.5);
					planes.push(line);
				}
			}
			planes.push(hinge);
		}
		let zoom = (size[0] as f32 / 1280.).min(size[1] as f32 / 720.)
			* card.map_or(1., |c| 1. + 0.05 * ((c.to - at) / (c.to - c.from)) as f32);
		let center = [640., if card.is_some() { 372. } else { 360. }, 0.];
		Stage {
			camera: Camera {
				look: center,
				focus: center,
				zoom,
				ambient: 1.,
				aperture: 0.,
				..Camera::default()
			},
			planes,
			opacity: 1.,
		}
	}
}
