use std::rc::Rc;

use super::{
	AnimControl, AnimKind, AnimPlayState, Direction, Fill, FramePolicy, Keyframe, Pace, Timing,
	restyled, tick,
};
use crate::{
	ComputedStyle, Document, NodeId, Tag,
	css::{self, Length, Property as P, TimingFunction, Value},
	style::Vars,
};

/// A document with one styled `div` and a keyframes sheet. Styles are set
/// directly (the harness plays the style stage), so no restyle runs.
struct Harness {
	doc:    Document,
	node:   NodeId,
	styled: bool,
}

impl Harness {
	fn new(sheet: &str) -> Self {
		let mut doc = Document::new();
		let node = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, node);
		let errors = doc.add_sheet("test.css", sheet);
		assert!(errors.is_empty(), "{errors:?}");
		Self { doc, node, styled: false }
	}

	/// Runs the style-change hook like the style stage, then stores the base.
	fn restyle(&mut self, new: ComputedStyle) {
		let old = Rc::clone(&self.doc.nodes[self.node].style.base);
		let old = self.styled.then_some(&*old);
		let styles = &self.doc.styles;
		restyled(
			&mut self.doc.nodes,
			&mut self.doc.anim,
			self.doc.now,
			self.doc.reduced_motion,
			self.node,
			old,
			None,
			&new,
			|name| styles.sheet_keyframes(name),
		);
		self.doc.nodes[self.node].style.base = Rc::new(new);
		self.styled = true;
	}

	/// Moves the node to the end of its parent (DOM `append` of an attached
	/// node).
	fn reappend(&mut self) {
		let parent = self.doc.parent(self.node).expect("attached");
		self.doc.append(parent, self.node);
	}

	/// Advances the timeline; returns whether animations keep running.
	fn at(&mut self, ms: f64) -> bool {
		self.doc.now = ms;
		tick(&mut self.doc)
	}

	fn value(&self, p: P) -> Option<Value> {
		self.doc.nodes[self.node]
			.anim
			.overlay()
			.iter()
			.find(|(q, _)| *q == p)
			.map(|(_, v)| v.clone())
	}

	fn opacity(&self) -> Option<f32> {
		match self.value(P::Opacity) {
			Some(Value::Number(n)) => Some(n),
			None => None,
			other => panic!("unexpected opacity {other:?}"),
		}
	}

	fn animate(&mut self, frames: Vec<Keyframe>, timing: Timing) -> super::AnimId {
		self.doc.animate(self.node, frames, timing)
	}
}

fn style(decls: &[(P, &str)]) -> ComputedStyle {
	let mut s = ComputedStyle::initial();
	for (p, text) in decls {
		for (q, v) in css::parse_expanded(*p, text).expect("valid css") {
			s.set(q, v);
		}
	}
	s
}

fn opacity_frame(value: f32) -> Keyframe {
	Keyframe::new().set(P::Opacity, value)
}

#[track_caller]
fn assert_close(actual: Option<f32>, expected: f32) {
	let actual = actual.expect("value animated");
	assert!((actual - expected).abs() < 1e-3, "expected {expected}, got {actual}");
}

#[test]
fn transition_samples_linearly_and_ends() {
	let mut h = Harness::new("");
	h.restyle(style(&[(P::Transition, "opacity .3s linear"), (P::Opacity, "0")]));
	assert_eq!(h.opacity(), None, "first style never transitions");
	h.restyle(style(&[(P::Transition, "opacity .3s linear"), (P::Opacity, "1")]));
	assert_eq!(h.opacity(), Some(0.0), "first frame shows the start value");
	assert!(h.at(150.0));
	assert_close(h.opacity(), 0.5);
	assert!(!h.at(300.0), "finished transitions stop requesting frames");
	assert_eq!(h.opacity(), None);
}

#[test]
fn logical_transition_targets_cover_the_mapped_physical_side() {
	let mut h = Harness::new("");
	let style = |bottom| {
		style(&[
			(P::WritingMode, "vertical-rl"),
			(P::Direction, "rtl"),
			(P::Transition, "margin-inline 1s linear"),
			(P::MarginBottom, bottom),
		])
	};
	h.restyle(style("0px"));
	h.restyle(style("40px"));
	h.at(500.0);
	assert_eq!(h.value(P::MarginBottom), Some(Value::Length(Length::Px(20.0))));
	assert_eq!(h.value(P::MarginLeft), None);
}

#[test]
fn transition_delay_fills_backwards_and_zero_duration_skips() {
	let mut h = Harness::new("");
	h.restyle(style(&[(P::Transition, "opacity .2s linear .1s"), (P::Opacity, "0")]));
	h.restyle(style(&[(P::Transition, "opacity .2s linear .1s"), (P::Opacity, "1")]));
	assert!(h.at(50.0));
	assert_eq!(h.opacity(), Some(0.0));
	h.at(200.0);
	assert_close(h.opacity(), 0.5);
	h.at(300.0);
	assert_eq!(h.opacity(), None);

	// Uncovered properties and zero combined durations do not transition.
	h.restyle(style(&[(P::Transition, "opacity 0s .0s"), (P::Opacity, "0")]));
	assert_eq!(h.opacity(), None);
	h.restyle(style(&[(P::Transition, "transform .3s"), (P::Opacity, "1")]));
	assert_eq!(h.opacity(), None);
	assert!(!h.at(310.0));
}

#[test]
fn reversing_mid_flight_shortens_the_return() {
	let mut h = Harness::new("");
	h.restyle(style(&[(P::Transition, "opacity 1s linear"), (P::Opacity, "0")]));
	h.restyle(style(&[(P::Transition, "opacity 1s linear"), (P::Opacity, "1")]));
	h.at(500.0);
	assert_close(h.opacity(), 0.5);
	h.restyle(style(&[(P::Transition, "opacity 1s linear"), (P::Opacity, "0")]));
	assert_close(h.opacity(), 0.5);
	h.at(750.0);
	assert_close(h.opacity(), 0.25);
	assert!(!h.at(1000.0), "the reversed transition runs half the duration");
	assert_eq!(h.opacity(), None);
}

#[test]
fn a_reversible_keyframe_changes_speed_without_jumping_and_can_drain_after_rest() {
	let mut h = Harness::new("@keyframes tide { from { opacity: 0 } to { opacity: 1 } }");
	h.doc.set_reversible_animations(&["tide"]);
	let open = || style(&[(P::Animation, "tide 820ms linear backwards")]);
	let close = || style(&[(P::Animation, "tide 630ms linear reverse both")]);
	h.restyle(close());
	assert_eq!(h.opacity(), Some(0.0), "an unseen surface cannot flash open");
	h.restyle(open());
	h.at(410.0);
	h.restyle(close());
	assert_close(h.opacity(), 0.5);
	h.at(567.5);
	assert_close(h.opacity(), 0.25);
	h.restyle(open());
	assert_close(h.opacity(), 0.25);
	h.at(5000.0);
	h.restyle(close());
	assert_close(h.opacity(), 1.0);
	h.at(5630.0);
	assert_close(h.opacity(), 0.0);
}

#[test]
fn retargeting_starts_from_the_current_value() {
	let mut h = Harness::new("");
	h.restyle(style(&[(P::Transition, "opacity 1s linear"), (P::Opacity, "0")]));
	h.restyle(style(&[(P::Transition, "opacity 1s linear"), (P::Opacity, "1")]));
	h.at(500.0);
	h.restyle(style(&[(P::Transition, "opacity 1s linear"), (P::Opacity, ".3")]));
	h.at(1000.0);
	assert_close(h.opacity(), 0.4);
	assert!(h.at(1499.0));
	assert!(!h.at(1500.0));
}

#[test]
fn cubic_bezier_out_easing() {
	let mut h = Harness::new("");
	h.restyle(style(&[(P::Transition, "opacity 1s cubic-bezier(.16,1,.3,1)"), (P::Opacity, "0")]));
	h.restyle(style(&[(P::Transition, "opacity 1s cubic-bezier(.16,1,.3,1)"), (P::Opacity, "1")]));
	h.at(500.0);
	let expected = TimingFunction::CubicBezier(0.16, 1.0, 0.3, 1.0).evaluate(0.5);
	assert!(expected > 0.9, "out-expo-like curve is nearly done halfway");
	assert_close(h.opacity(), expected);
}

#[test]
fn transform_list_transitions_to_none() {
	let mut h = Harness::new("");
	let t = "transform .1s linear";
	h.restyle(style(&[(P::Transition, t), (P::Transform, "translateY(6px) scale(.985)")]));
	h.restyle(style(&[(P::Transition, t), (P::Transform, "none")]));
	h.at(50.0);
	let Some(Value::Transforms(list)) = h.value(P::Transform) else {
		panic!("transform not animated");
	};
	let m = css::transform_matrix(&list, &css::LengthContext::default(), 100.0, 100.0);
	assert!((m.w_axis.y - 3.0).abs() < 1e-3, "ty {}", m.w_axis.y);
	assert!((m.x_axis.x - 0.9925).abs() < 1e-4, "sx {}", m.x_axis.x);
}

#[test]
fn display_none_cancels_css_effects() {
	let mut h = Harness::new("@keyframes p { from { opacity: 0 } to { opacity: 1 } }");
	h.restyle(style(&[(P::Animation, "p 1s linear infinite"), (P::Transition, "color 1s")]));
	h.restyle(style(&[
		(P::Animation, "p 1s linear infinite"),
		(P::Transition, "color 1s"),
		(P::Color, "red"),
	]));
	assert!(h.value(P::Color).is_some() && h.opacity().is_some());
	h.restyle(style(&[(P::Animation, "p 1s linear infinite"), (P::Display, "none")]));
	assert!(h.doc.nodes[h.node].anim.overlay().is_empty());
	assert!(!h.at(100.0));
	// Rendering again restarts the animation from its beginning.
	h.restyle(style(&[(P::Animation, "p 1s linear infinite")]));
	h.at(350.0);
	assert_close(h.opacity(), 0.25);
}

#[test]
fn keyframes_with_per_keyframe_easing() {
	let mut h = Harness::new(
		"@keyframes k {
			0% { opacity: 0; animation-timing-function: linear }
			50% { opacity: 1; animation-timing-function: steps(2, end) }
			100% { opacity: 0 }
		}",
	);
	h.restyle(style(&[(P::Animation, "k 1s ease")]));
	assert_eq!(h.opacity(), Some(0.0));
	h.at(250.0);
	assert_close(h.opacity(), 0.5);
	h.at(600.0);
	assert_close(h.opacity(), 1.0);
	h.at(800.0);
	assert_close(h.opacity(), 0.5);
	assert!(!h.at(1000.0));
	assert_eq!(h.opacity(), None, "fill none drops the value at the end");
}

#[test]
fn running_logical_keyframes_remap_without_restarting() {
	let mut h = Harness::new(
		"@keyframes k {
			from { margin-left:12px; margin-inline-start:0px }
			to { margin-left:12px; margin-inline-start:40px }
		}",
	);
	let style = |direction| style(&[(P::Animation, "k 1s linear"), (P::Direction, direction)]);
	h.restyle(style("ltr"));
	h.at(250.0);
	assert_eq!(h.value(P::MarginLeft), Some(Value::Length(Length::Px(10.0))));
	assert_eq!(h.value(P::MarginRight), None);

	h.restyle(style("rtl"));
	h.at(500.0);
	assert_eq!(h.value(P::MarginLeft), Some(Value::Length(Length::Px(12.0))));
	assert_eq!(h.value(P::MarginRight), Some(Value::Length(Length::Px(20.0))));
}

#[test]
fn shared_offsets_implicit_keyframes_and_vars() {
	let sheet = "@keyframes beat { 0% { opacity: 0 } 70%, 100% { opacity: 1 } }
		@keyframes bump { 30% { opacity: var(--o) } }";
	let mut h = Harness::new(sheet);
	h.restyle(style(&[(P::Animation, "beat 1s linear")]));
	h.at(350.0);
	assert_close(h.opacity(), 0.5);
	h.at(850.0);
	assert_close(h.opacity(), 1.0);

	let mut h = Harness::new(sheet);
	let mut s = style(&[(P::Animation, "bump 1s linear")]);
	s.vars = Rc::new(Vars::from_iter([(Rc::from("--o"), Rc::from(".5"))]));
	h.restyle(s);
	h.at(150.0);
	assert_close(h.opacity(), 0.75);
	h.at(650.0);
	assert_close(h.opacity(), 0.75);
}

#[test]
fn fill_modes_and_delays() {
	let sheet = "@keyframes g { from { opacity: 1 } to { opacity: 0 } }";
	let mut h = Harness::new(sheet);
	h.restyle(style(&[(P::Animation, "g 1s linear .5s both")]));
	assert_eq!(h.opacity(), Some(1.0));
	h.at(250.0);
	assert_eq!(h.opacity(), Some(1.0));
	h.at(1000.0);
	assert_close(h.opacity(), 0.5);
	assert!(!h.at(1500.0));
	assert_eq!(h.opacity(), Some(0.0));
	h.at(3000.0);
	assert_eq!(h.opacity(), Some(0.0));

	let mut h = Harness::new(sheet);
	h.restyle(style(&[(P::Animation, "g 1s linear .5s")]));
	h.at(250.0);
	assert_eq!(h.opacity(), None);
	h.at(1000.0);
	assert_close(h.opacity(), 0.5);
	h.at(1600.0);
	assert_eq!(h.opacity(), None);
}

#[test]
fn infinite_alternate_and_negative_delay() {
	let sheet = "@keyframes p { from { opacity: 0 } to { opacity: 1 } }";
	let mut h = Harness::new(sheet);
	h.restyle(style(&[(P::Animation, "p 100ms linear infinite alternate")]));
	assert!(h.at(25.0));
	assert_close(h.opacity(), 0.25);
	h.at(125.0);
	assert_close(h.opacity(), 0.75);
	assert!(h.at(1030.0));
	assert_close(h.opacity(), 0.3);

	let mut h = Harness::new(sheet);
	h.restyle(style(&[(P::Animation, "p 100ms linear -50ms infinite")]));
	assert_close(h.opacity(), 0.5);
}

#[test]
fn animation_restarts_only_when_its_name_is_re_added() {
	let mut h = Harness::new("@keyframes p { from { opacity: 0 } to { opacity: 1 } }");
	let on = || style(&[(P::Animation, "p 100ms linear")]);
	h.restyle(on());
	h.at(50.0);
	assert_close(h.opacity(), 0.5);
	h.restyle(on());
	h.at(60.0);
	assert_close(h.opacity(), 0.6);
	h.restyle(style(&[]));
	assert_eq!(h.opacity(), None);
	h.restyle(on());
	h.at(110.0);
	assert_close(h.opacity(), 0.5);
}

#[test]
fn a_finished_animation_retimed_while_paused_resumes_from_the_timeline() {
	// An entrance that finished, then had its delay pulled far back (a still
	// showing arrivals as arrived), was paused (hidden) and got its own delay
	// back while paused: resumed, it is over again, not frozen at its start.
	let mut h = Harness::new("@keyframes p { from { opacity: 0 } to { opacity: 1 } }");
	let arrive = |delay: &str, state: &str| {
		style(&[
			(P::Animation, &format!("p 100ms linear {delay} backwards")),
			(P::AnimationPlayState, state),
		])
	};
	h.restyle(arrive("0s", "running"));
	assert!(!h.at(500.0), "the entrance finished");
	h.restyle(arrive("-60s", "running"));
	h.at(516.0);
	h.restyle(arrive("-60s", "paused"));
	h.restyle(arrive("0s", "paused"));
	h.at(600.0);
	assert_eq!(h.opacity(), None, "held past its end while paused");
	h.restyle(arrive("0s", "running"));
	h.at(616.0);
	assert_eq!(h.opacity(), None, "still over once resumed");

	// Paused before it ends, it resumes where it was paused.
	let mut h = Harness::new("@keyframes p { from { opacity: 0 } to { opacity: 1 } }");
	h.restyle(arrive("-60s", "running"));
	h.at(16.0);
	h.restyle(arrive("-60s", "paused"));
	h.restyle(arrive("0s", "paused"));
	assert_close(h.opacity(), 0.16);
	h.at(1000.0);
	h.restyle(arrive("0s", "running"));
	h.at(1050.0);
	assert_close(h.opacity(), 0.66);
	assert!(!h.at(1100.0));
	assert_eq!(h.opacity(), None);
}

#[test]
fn waapi_even_offsets_pause_seek_and_finish() {
	let mut h = Harness::new("");
	h.restyle(style(&[]));
	let frames = vec![opacity_frame(0.0), opacity_frame(1.0), opacity_frame(0.5)];
	let id = h.animate(frames, Timing { duration: 1000.0, ..Timing::default() });
	assert_eq!(h.opacity(), Some(0.0));
	assert_eq!(h.doc.anim_duration(id), Some(1000.0));
	h.at(250.0);
	assert_close(h.opacity(), 0.5);
	h.at(750.0);
	assert_close(h.opacity(), 0.75);

	h.doc.anim_pause(id);
	assert!(!h.at(900.0), "paused animations need no frames");
	assert_close(h.opacity(), 0.75);
	assert_eq!(h.doc.anim_current_time(id), Some(750.0));
	assert_eq!(h.doc.anim_state(id), Some(AnimPlayState::Paused));
	h.doc.anim_seek(id, 500.0);
	assert_close(h.opacity(), 1.0);

	h.doc.anim_play(id);
	assert_eq!(h.doc.anim_state(id), Some(AnimPlayState::Running));
	assert!(h.at(1150.0));
	assert_close(h.opacity(), 0.75);
	assert!(h.doc.take_finished().is_empty());
	assert!(!h.at(1400.0));
	assert_eq!(h.doc.take_finished(), vec![id]);
	assert!(h.doc.take_finished().is_empty());
	assert_eq!(h.opacity(), None);
	assert_eq!(h.doc.anim_state(id), None);
}

#[test]
fn cancel_then_restart_between_ticks_preserves_sparse_offsets_and_finish() {
	let mut h = Harness::new("");
	h.restyle(style(&[(P::Opacity, "1")]));
	let timing = Timing { duration: 800.0, ..Timing::default() };
	let first = h.animate(vec![opacity_frame(0.0)], timing);
	assert!(h.at(400.0));
	assert_close(h.opacity(), 0.5);
	h.doc.anim_cancel(first);
	assert_eq!(h.opacity(), None);
	let second = h.animate(
		vec![
			opacity_frame(0.0),
			opacity_frame(0.8),
			opacity_frame(0.2).at(0.25),
			opacity_frame(0.6),
			opacity_frame(1.0),
		],
		timing,
	);
	assert!(h.at(500.0));
	assert_close(h.opacity(), 0.8);
	assert!(h.at(900.0));
	assert_close(h.opacity(), 0.6);
	assert!(!h.at(1200.0));
	assert_eq!(h.opacity(), None);
	assert_eq!(h.doc.take_finished(), [second]);
}

#[test]
fn document_seek_replays_pending_motion_but_keeps_paused_and_finished_times() {
	let mut doc = Document::new();
	let node = doc.create(Tag::Div);
	let body = doc.body();
	doc.append(body, node);
	doc.update(0.0);
	let id = doc.animate(node, vec![opacity_frame(0.0), opacity_frame(1.0)], Timing {
		duration: 1000.0,
		fill: Fill::Both,
		..Timing::default()
	});
	doc.anim_defer_start(id);
	let opacity = |doc: &Document| doc.node(node).style.computed.number(P::Opacity);

	for ms in [250.0, 750.0, 250.0] {
		doc.seek_animations(ms);
		doc.flush();
		assert_eq!(doc.anim_current_time(id), Some(ms));
		assert_close(opacity(&doc), (ms / 1000.0) as f32);
	}
	doc.update(50.0);
	assert_eq!(doc.anim_current_time(id), Some(300.0), "seek ends the pending-start wait");
	assert_close(opacity(&doc), 0.3);

	doc.anim_pause(id);
	doc.seek_animations(500.0);
	assert_eq!(doc.anim_current_time(id), Some(300.0));
	assert_close(opacity(&doc), 0.3);

	doc.anim_play(id);
	doc.seek_animations(1000.0);
	assert_eq!(doc.anim_state(id), Some(AnimPlayState::Finished));
	assert_close(opacity(&doc), 1.0);
	assert!(!doc.animating(), "a seek processes completion without another clock tick");
	assert_eq!(doc.take_finished(), vec![id]);
	doc.seek_animations(0.0);
	assert_eq!(doc.anim_current_time(id), Some(1000.0));
	assert_close(opacity(&doc), 1.0);
	assert!(doc.take_finished().is_empty());
}

#[test]
fn a_deferred_start_holds_the_first_frame_until_two_ticks_pass() {
	let mut h = Harness::new("");
	h.restyle(style(&[]));
	let frames = || vec![opacity_frame(0.0), opacity_frame(1.0)];
	let id = h.animate(frames(), Timing { duration: 100.0, ..Timing::default() });
	h.doc.anim_defer_start(id);
	// The frame paying for the change runs long: its time does not count.
	assert!(h.at(40.0), "a pending start asks for the frames it counts");
	assert_eq!(h.opacity(), Some(0.0));
	assert!(h.at(48.0));
	assert_eq!(h.opacity(), Some(0.0), "the clock starts at the second tick");
	h.at(98.0);
	assert_close(h.opacity(), 0.5);
	assert!(!h.at(148.0), "it ends a duration after its start");
	assert_eq!(h.doc.take_finished(), vec![id]);

	// A seek ends the wait.
	let id = h.animate(frames(), Timing { duration: 100.0, ..Timing::default() });
	h.doc.anim_defer_start(id);
	h.doc.anim_seek(id, 25.0);
	h.at(158.0);
	assert_close(h.opacity(), 0.35);
}

#[test]
fn new_keyframes_go_on_from_the_same_point_of_the_run() {
	let mut h = Harness::new("");
	h.restyle(style(&[]));
	let timing = Timing { duration: 100.0, fill: Fill::Forwards, ..Timing::default() };
	let id = h.animate(vec![opacity_frame(0.0), opacity_frame(0.4)], timing);
	h.doc.anim_defer_start(id);
	h.doc
		.anim_set_keyframes(id, vec![opacity_frame(0.2), opacity_frame(1.0)]);
	assert_close(h.opacity(), 0.2);
	h.at(40.0);
	h.at(48.0);
	assert_close(h.opacity(), 0.2);
	h.at(98.0);
	assert_close(h.opacity(), 0.6);
	h.doc
		.anim_set_keyframes(id, vec![opacity_frame(0.0), opacity_frame(0.5)]);
	assert_close(h.opacity(), 0.25);
	assert!(!h.at(148.0), "it still ends a duration after its start");
	assert_eq!(h.doc.take_finished(), vec![id]);
	assert_close(h.opacity(), 0.5);
}

#[test]
fn waapi_fill_forwards_is_replaced_by_later_fill() {
	let mut h = Harness::new("");
	h.restyle(style(&[]));
	let fill = |duration| Timing { duration, fill: Fill::Forwards, ..Timing::default() };
	let a = h.animate(vec![opacity_frame(0.0), opacity_frame(0.4)], fill(100.0));
	let b = h.animate(vec![opacity_frame(0.6), opacity_frame(0.8)], fill(200.0));
	h.at(150.0);
	assert_close(h.opacity(), 0.75);
	assert_eq!(h.doc.anim_state(a), Some(AnimPlayState::Finished));
	assert!(!h.at(200.0));
	assert_eq!(h.doc.take_finished(), vec![a, b]);
	assert_eq!(h.doc.anim_state(a), None, "fully replaced");
	assert_eq!(h.doc.anim_state(b), Some(AnimPlayState::Finished));
	assert_close(h.opacity(), 0.8);
	h.doc.anim_cancel(b);
	assert_eq!(h.opacity(), None);
}

#[test]
fn inline_bindings_follow_the_theme_but_keyframes_snapshot_it_until_replaced() {
	#[derive(Debug, PartialEq)]
	struct Size;
	impl std::fmt::Display for Size {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			f.write_str("var(--size)")
		}
	}
	impl css::Binding for Size {
		fn resolve(&self, vars: &mut dyn css::Variables) -> Option<Value> {
			vars.length("--size").map(Value::Length)
		}
	}

	let mut doc = Document::new();
	let parent = doc.body();
	let node = doc.create(Tag::Div);
	doc.append(parent, node);
	doc.style(parent).var("--size", Length::Px(36.0));
	doc.style(node).bind(P::Height, Size);
	doc.update(0.0);

	let frames = || vec![Keyframe::new().set(P::Width, 12), Keyframe::new().bind(P::Width, Size)];
	let id = doc.animate(node, frames(), Timing {
		duration: 100.0,
		fill: Fill::Both,
		..Timing::default()
	});
	doc.style(parent).var("--size", Length::Px(60.0));
	doc.update(50.0);
	let computed = &doc.node(node).style().computed;
	assert_eq!(computed.px(P::Height, 0.0), 60.0);
	assert_eq!(computed.px(P::Width, 0.0), 24.0);
	doc.anim_set_keyframes(id, frames());
	doc.update(50.0);
	assert_eq!(doc.node(node).style().computed.px(P::Width, 0.0), 36.0);
}

#[test]
fn waapi_neutral_keyframes_shorthands_and_vars() {
	let mut h = Harness::new("@keyframes p { from { opacity: 0 } to { opacity: 1 } }");
	let mut s = style(&[(P::Animation, "p 100ms linear infinite")]);
	s.vars = Rc::new(Vars::from_iter([(Rc::from("--r"), Rc::from("10px"))]));
	h.restyle(s);
	// The single keyframe at 50% animates from and to the underlying value,
	// which here is the CSS animation beneath.
	let dip = opacity_frame(1.0).at(0.5).text(P::BorderRadius, "var(--r)");
	let id = h.animate(vec![dip], Timing { duration: 100.0, ..Timing::default() });
	h.at(25.0);
	// Underlying 0.25 at 25 ms, halfway to the keyframe value 1.
	assert_close(h.opacity(), 0.625);
	assert_eq!(
		h.value(P::BorderTopLeftRadius),
		Some(Value::Radius(Length::Px(5.0), Length::Px(5.0)))
	);
	h.doc.anim_finish(id);
	assert_eq!(h.doc.take_finished(), vec![id]);
	assert_eq!(h.value(P::BorderTopLeftRadius), None);
	assert_close(h.opacity(), 0.25);
}

#[test]
fn moving_a_node_restarts_its_css_animations() {
	let mut h = Harness::new("@keyframes p { from { opacity: 0 } to { opacity: 1 } }");
	h.restyle(style(&[(P::Animation, "p 100ms linear infinite")]));
	h.at(50.0);
	assert_close(h.opacity(), 0.5);

	// `parent.append(child)` of an attached child: removed and re-inserted.
	h.reappend();
	assert_eq!(h.opacity(), None, "disconnection cancels CSS animations at once");
	assert!(h.at(100.0));
	assert_close(h.opacity(), 0.0);
	h.at(125.0);
	assert_close(h.opacity(), 0.25);
}

#[test]
fn a_lifted_node_keeps_its_css_animations_when_reinserted_by_the_next_tick() {
	let mut h = Harness::new("@keyframes p { from { opacity: 0 } to { opacity: 1 } }");
	h.restyle(style(&[(P::Animation, "p 100ms linear infinite")]));
	h.at(50.0);
	let parent = h.doc.parent(h.node).expect("attached");
	let other = h.doc.create(Tag::Div);
	h.doc.append(parent, other);
	h.doc.lift(h.node);
	h.doc.append(other, h.node);
	h.at(60.0);
	assert_close(h.opacity(), 0.6);

	// Still out of the document at the next tick: disconnected after all.
	h.doc.lift(h.node);
	h.at(70.0);
	assert_eq!(h.opacity(), None);
	h.doc.append(parent, h.node);
	h.at(100.0);
	assert_close(h.opacity(), 0.0);
}

#[test]
fn moving_a_node_keeps_waapi_animations() {
	let mut h = Harness::new("");
	h.restyle(style(&[]));
	let id = h.animate(vec![opacity_frame(0.0), opacity_frame(1.0)], Timing {
		duration: 100.0,
		..Timing::default()
	});
	h.at(40.0);
	h.reappend();
	h.at(50.0);
	assert_close(h.opacity(), 0.5);
	assert_eq!(h.doc.anim_state(id), Some(AnimPlayState::Running));
}

#[test]
fn moved_node_does_not_transition_from_its_old_style() {
	let mut h = Harness::new("");
	let t = "opacity 100ms linear";
	h.restyle(style(&[(P::Transition, t), (P::Opacity, "0")]));
	h.restyle(style(&[(P::Transition, t), (P::Opacity, "1")]));
	h.at(50.0);
	assert_close(h.opacity(), 0.5);

	h.reappend();
	assert_eq!(h.opacity(), None, "disconnection cancels transitions");
	h.at(60.0);
	// The re-inserted element's first style (e.g. inherited from a new parent)
	// has no before-change style.
	h.restyle(style(&[(P::Transition, t), (P::Opacity, ".2")]));
	assert_eq!(h.opacity(), None);
	h.at(70.0);
	// Later changes transition normally again.
	h.restyle(style(&[(P::Transition, t), (P::Opacity, ".6")]));
	h.at(120.0);
	assert_close(h.opacity(), 0.4);
}

#[test]
fn removed_nodes_drop_their_animations() {
	let mut h = Harness::new("");
	h.restyle(style(&[]));
	let id = h.animate(vec![opacity_frame(0.0), opacity_frame(1.0)], Timing {
		duration: 100.0,
		..Timing::default()
	});
	h.doc.remove(h.node);
	assert!(!h.at(50.0));
	assert_eq!(h.doc.anim_state(id), None);
	h.doc.anim_pause(id);
	h.doc.anim_cancel(id);
}

#[test]
fn keyframe_px_follow_the_zoom_but_the_underlying_value_does_not_twice() {
	let mut h = Harness::new("@keyframes s { from { padding-top: 10px } }");
	// Computed: zoom 2, padding 8px (4px declared).
	h.restyle(style(&[(P::Animation, "s 1s linear"), (P::Zoom, "2"), (P::PaddingTop, "8px")]));
	let padding = |h: &Harness| match h.value(P::PaddingTop) {
		Some(Value::Length(Length::Px(v))) => v,
		other => panic!("unexpected padding {other:?}"),
	};
	assert_eq!(padding(&h), 20.0);
	h.at(500.0);
	assert_eq!(padding(&h), 14.0, "halfway from 20px to the underlying 8px");
}

#[test]
fn update_requests_frames_for_transitions_its_own_restyle_starts() {
	let mut doc = Document::new();
	let errors =
		doc.add_sheet("test.css", ".a{opacity:0;transition:opacity 100ms linear}.a.on{opacity:1}");
	assert!(errors.is_empty(), "{errors:?}");
	let node = doc.create(Tag::Div);
	doc.add_class(node, "a");
	let body = doc.body();
	doc.append(body, node);
	assert!(!doc.update(0.0), "nothing runs before the class change");
	doc.add_class(node, "on");
	assert!(doc.update(16.0), "the transition started by this update's restyle needs frames");
	assert!(!doc.update(200.0), "the finished transition needs none");
}

#[test]
fn flat_keyframe_stretches_wake_at_their_next_change_instead_of_ticking() {
	let mut doc = Document::new();
	#[expect(clippy::literal_string_with_formatting_args, reason = "test CSS contains braces")]
	let errors = doc.add_sheet(
		"test.css",
		"@keyframes blink{0%,50%{opacity:1}75%,100%{opacity:0}}@keyframes \
		 fade{from{opacity:0}to{opacity:1}}@keyframes \
		 tick{from{opacity:1}to{opacity:0}}.blink{animation:blink 1s linear \
		 infinite}.fade{animation:fade 1s linear infinite}.steps{animation:tick 1s steps(2) \
		 infinite}",
	);
	assert!(errors.is_empty(), "{errors:?}");
	let node = doc.create(Tag::Div);
	doc.add_class(node, "blink");
	let body = doc.body();
	doc.append(body, node);
	let wake = |doc: &Document| doc.wake.expect("a wake-up is scheduled");
	let opacity = |doc: &Document| doc.node(node).style.computed.number(P::Opacity);

	assert!(!doc.update(0.0), "opacity holds at 1 until 50%: no frame per refresh");
	assert!((wake(&doc) - 500.0).abs() < 1e-6, "woken where the fade starts");
	assert!(!doc.update(100.0));
	assert!(doc.update(600.0), "the fade changes on every frame");
	assert_close(opacity(&doc), 0.6);
	assert!(!doc.update(800.0), "opacity holds at 0 from 75%");
	assert!((wake(&doc) - 1000.0).abs() < 1e-6, "the wrap back to 1 is a change");
	assert!(!doc.update(1000.0));
	assert_eq!(opacity(&doc), Some(1.0));
	assert!((wake(&doc) - 1500.0).abs() < 1e-6, "the next iteration holds again");

	doc.remove_class(node, "blink");
	doc.add_class(node, "steps");
	doc.update(1100.0);
	assert!(!doc.update(1200.0), "a steps() plateau holds");
	let next = doc.anim.next_change().expect("running");
	assert!((1600.0..1600.1).contains(&next), "the next step is the next change: {next}");

	doc.remove_class(node, "steps");
	doc.add_class(node, "fade");
	assert!(doc.update(1700.0), "a continuous animation ticks every frame");
	assert!(doc.update(1708.0));
}

#[test]
fn endless_animations_started_apart_step_on_the_shared_beat() {
	let (mut doc, nodes) = doc_with(
		"@keyframes tick{from{opacity:1}to{opacity:0}}
		 .on{animation:tick 1s steps(10) infinite}
		 .once{animation:tick 1s steps(10)}",
		&["a", "b", "c"],
	);
	let [a, b, c] = nodes[..] else { unreachable!() };
	doc.update(0.0);
	doc.add_class(a, "on");
	doc.update(10.0);
	doc.add_class(b, "on");
	doc.update(130.0);
	// Each started off the beat: `a` steps from 0, `b` from 100, so both change
	// at 200, 300… instead of at 110, 210… and 230, 330….
	assert_close(computed_opacity(&doc, a), 0.9);
	assert_eq!(computed_opacity(&doc, b), Some(1.0), "started on the beat before 130");
	let mut frames = Vec::new();
	while let Some(at) = doc.wake.filter(|&at| at < 1000.0) {
		assert!(!doc.update(at), "steps hold between wake-ups");
		frames.push(at);
	}
	assert_eq!(frames.len(), 8, "one frame per shared step, 200 through 900: {frames:?}");
	assert_close(computed_opacity(&doc, a), 0.1);
	assert_close(computed_opacity(&doc, b), 0.2);

	// A finite animation keeps its exact start: its steps are its own.
	doc.add_class(c, "once");
	doc.update(1030.0);
	doc.update(1120.0);
	assert_eq!(computed_opacity(&doc, c), Some(1.0), "its first step still shows 90 ms in");
}

#[test]
fn a_frame_policy_sets_the_beat_endless_animations_start_on() {
	let (mut doc, nodes) = doc_with(
		"@keyframes tick{from{opacity:1}to{opacity:0}}.on{animation:tick 1s steps(10) infinite}",
		&["a", "b"],
	);
	let [a, b] = nodes[..] else { unreachable!() };
	assert_eq!(doc.frame_policy().beat_floor(130.0), 100.0, "50 ms by default");
	let beat = Some(std::time::Duration::from_millis(200));
	doc.set_frame_policy(crate::anim::FramePolicy { beat, ..Default::default() });
	assert_eq!(doc.frame_policy().beat_floor(130.0), 0.0);
	doc.update(0.0);
	doc.update(130.0);
	doc.add_class(a, "on");
	doc.update(150.0);
	assert_close(computed_opacity(&doc, a), 0.9);
	doc.set_frame_policy(crate::anim::FramePolicy { beat: None, ..Default::default() });
	assert_eq!(doc.frame_policy().beat_floor(130.0), 130.0, "no beat: its own time");
	doc.add_class(b, "on");
	doc.update(230.0);
	assert_eq!(computed_opacity(&doc, b), Some(1.0), "started at 230");
}

#[test]
fn a_delayed_transition_started_by_a_timer_wakes_an_idle_window() {
	let (mut doc, nodes) =
		doc_with(".card{opacity:0;transition:opacity 200ms linear 100ms}.card.on{opacity:1}", &[
			"card",
		]);
	let card = nodes[0];
	doc.update(0.0);
	doc.after_for(card, 50.0, move |doc| doc.add_class(card, "on"));

	doc.begin_layout_batch();
	assert!(!doc.update(50.0));
	doc.run_callbacks();
	doc.finish_layout(|_| {});
	assert!(!doc.schedule_motion(), "no continuous refresh during the delay");
	assert_eq!(doc.next_timer_due(), Some(150.0));

	assert!(doc.update(150.0), "the wake starts continuous sampling");
	doc.update(250.0);
	assert_close(computed_opacity(&doc, card), 0.5);
}

#[test]
fn an_occluded_document_asks_no_frames_for_animation_steps() {
	let (mut doc, nodes) = doc_with(
		"@keyframes tick{from{opacity:1}to{opacity:0}}.on{animation:tick 1s steps(10) infinite}",
		&["on"],
	);
	doc.update(0.0);
	assert!(doc.wake.is_some_and(|at| at < 101.0), "in view, it wakes for the next step");
	doc.set_occluded(true);
	doc.update(150.0);
	assert_eq!(doc.wake, None, "out of sight, steps ask for nothing");
	doc.wake_at(400.0);
	doc.update(300.0);
	assert_eq!(doc.wake, Some(400.0), "the app's own wake-ups stand");

	doc.set_occluded(false);
	doc.update(450.0);
	assert_close(computed_opacity(&doc, nodes[0]), 0.6);
	assert!(
		doc.wake.is_some_and(|at| (500.0..501.0).contains(&at)),
		"back in view, the clock ran on: {:?}",
		doc.wake
	);
}

/// The default frame policy at `pace`.
fn paced(pace: Pace) -> FramePolicy {
	FramePolicy { pace, ..FramePolicy::default() }
}

#[test]
fn ambient_pace_samples_endless_repaints_at_30_hz() {
	let sheet = "@keyframes pulse{from{opacity:1}to{opacity:.2}}
		 .p{animation:pulse 1.2s ease-in-out infinite}";
	let (mut doc, nodes) = doc_with(sheet, &["p"]);
	doc.set_frame_policy(paced(Pace::Ambient));
	doc.update(0.0);
	assert!(!doc.update(110.0), "between ticks it holds: no frame per refresh");
	assert_eq!(doc.wake, Some(4000.0 / 30.0), "woken on the next 30 Hz tick");
	let held = computed_opacity(&doc, nodes[0]);
	assert!(!doc.update(118.0));
	assert_eq!(computed_opacity(&doc, nodes[0]), held, "8 ms later it shows the same tick");
	doc.update(4000.0 / 30.0);
	assert_ne!(computed_opacity(&doc, nodes[0]), held, "the next tick moves it on");

	let (mut doc, nodes) = doc_with(sheet, &["p"]);
	doc.update(0.0);
	doc.update(110.0);
	let before = computed_opacity(&doc, nodes[0]);
	assert!(doc.update(118.0), "unpaced, it changes every frame");
	assert_ne!(computed_opacity(&doc, nodes[0]), before);
}

#[test]
fn display_rate_intro_leaves_other_effects_paced_and_stops_at_rest() {
	let sheet = "@keyframes intro{from{opacity:0}to{opacity:1}}
		@keyframes fade{from{opacity:1}to{opacity:0}}
		.open{animation:intro 1s linear both}
		.other{animation:fade 2s linear}
		.loop{animation:intro 1s steps(10) infinite}";
	let (mut doc, nodes) = doc_with(sheet, &["open", "other", "loop"]);
	doc.set_display_rate_animations(&["intro"]);
	doc.set_frame_policy(paced(Pace::Ambient));
	doc.update(0.0);
	doc.update(110.0);
	let intro = computed_opacity(&doc, nodes[0]);
	let other = computed_opacity(&doc, nodes[1]);
	assert!(doc.update(118.0), "the intro wants every refresh without input");
	assert_ne!(computed_opacity(&doc, nodes[0]), intro);
	assert_eq!(computed_opacity(&doc, nodes[1]), other);
	assert!(!doc.update(1050.0), "only paced effects remain");
	doc.update(2050.0);
	assert_eq!(computed_opacity(&doc, nodes[2]), Some(0.0));
	assert_eq!(doc.wake, Some(2100.0), "the idle loop wakes on its next step");
}

#[test]
fn ambient_pace_samples_endless_motion_at_60_hz() {
	let (mut doc, nodes) = doc_with(
		"@keyframes spin{to{transform:rotate(1turn)}}.s{animation:spin 1s linear infinite}",
		&["s"],
	);
	doc.set_frame_policy(paced(Pace::Ambient));
	let turn = |doc: &Document| doc.node(nodes[0]).style.computed.get(P::Transform).clone();
	doc.update(0.0);
	assert!(!doc.update(110.0), "between ticks it holds");
	assert_eq!(doc.wake, Some(7000.0 / 60.0), "woken on the next 60 Hz tick");
	let before = turn(&doc);
	assert!(!doc.update(115.0));
	assert_eq!(turn(&doc), before, "the same tick");
	doc.update(7000.0 / 60.0);
	assert_ne!(turn(&doc), before, "the next tick turns it on");
}

#[test]
fn frame_policy_caps_grids_without_changing_full_rate() {
	use super::AnimClass::{Motion, Repaint};
	for (pace, motion, repaint) in [
		(Pace::Ambient, Some(30.0), Some(30.0)),
		(Pace::Saving, Some(30.0), Some(15.0)),
		(Pace::Full, None, None),
	] {
		let policy = FramePolicy { max_hz: Some(30), ..paced(pace) };
		assert_eq!(policy.hz(Motion), motion);
		assert_eq!(policy.hz(Repaint), repaint);
		let uncapped = paced(pace);
		assert_eq!(uncapped.hz(Motion), pace.hz(Motion));
		assert_eq!(uncapped.hz(Repaint), pace.hz(Repaint));
	}
}

#[test]
fn a_motion_cap_paces_new_motion_only_after_its_grace() {
	let (mut doc, nodes) = doc_with(
		"@keyframes spin{to{transform:rotate(1turn)}}.s{animation:spin 1s linear infinite}",
		&["s"],
	);
	doc.set_motion_cap(nodes[0], Some(30));
	let turn = |doc: &Document| doc.node(nodes[0]).style.computed.get(P::Transform).clone();
	doc.update(0.0);
	doc.update(1000.0);
	let before = turn(&doc);
	doc.update(1004.0);
	assert_ne!(turn(&doc), before, "within its grace every frame turns it");
	// 4000 ms is a tick of the 30 Hz grid.
	doc.update(4000.0);
	let held = turn(&doc);
	assert!(!doc.update(4010.0), "past the grace it holds between ticks");
	assert_eq!(turn(&doc), held);
	doc.update(4000.0 + 1000.0 / 30.0);
	assert_ne!(turn(&doc), held, "the next 30 Hz tick turns it");
}

#[test]
fn grid_cap_uses_divisors_of_sixty() {
	for (fps, cap) in
		[(120, None), (60, None), (59, Some(30)), (30, Some(30)), (7, Some(6)), (0, None)]
	{
		assert_eq!(super::grid_cap(fps), cap);
	}
}

#[test]
fn capped_ambient_pace_samples_endless_motion_at_30_hz() {
	let (mut doc, nodes) = doc_with(
		"@keyframes spin{to{transform:rotate(1turn)}}.s{animation:spin 1s linear infinite}",
		&["s"],
	);
	doc.set_frame_policy(FramePolicy { max_hz: Some(30), ..paced(Pace::Ambient) });
	let turn = |doc: &Document| doc.node(nodes[0]).style.computed.get(P::Transform).clone();
	doc.update(0.0);
	assert!(!doc.update(110.0), "between ticks it holds");
	assert_eq!(doc.wake, Some(4000.0 / 30.0));
	let before = turn(&doc);
	assert!(!doc.update(120.0));
	assert_eq!(turn(&doc), before, "a tick of the 60 Hz grid does not advance it");
	doc.update(4000.0 / 30.0);
	assert_ne!(turn(&doc), before, "the next 30 Hz tick turns it on");
}

#[test]
fn saving_power_halves_the_rates() {
	let (mut doc, _) = doc_with(
		"@keyframes pulse{from{opacity:1}to{opacity:.2}}.p{animation:pulse 1.2s linear infinite}",
		&["p"],
	);
	doc.set_frame_policy(paced(Pace::Saving));
	doc.update(0.0);
	assert!(!doc.update(70.0));
	assert_eq!(doc.wake, Some(2000.0 / 15.0), "repaints at 15 Hz");

	let (mut doc, _) = doc_with(
		"@keyframes spin{to{transform:rotate(1turn)}}.s{animation:spin 1s linear infinite}",
		&["s"],
	);
	doc.set_frame_policy(paced(Pace::Saving));
	doc.update(0.0);
	assert!(!doc.update(70.0));
	assert_eq!(doc.wake, Some(3000.0 / 30.0), "motion at 30 Hz");
}

#[test]
fn what_an_endless_animation_changes_sets_its_pace() {
	#[allow(
		clippy::literal_string_with_formatting_args,
		reason = "CSS braces are literal, not formatting arguments"
	)]
	let rows: [(&str, &str, f64); 6] = [
		("from{opacity:1}to{opacity:.2}", "opacity repaints", 4000.0 / 30.0),
		(
			"from{background-position:130% 0}to{background-position:-30% 0}",
			"the tab glint repaints",
			4000.0 / 30.0,
		),
		(
			"from{background-size:100% 100%}to{background-size:200% 100%}",
			"background size repaints",
			4000.0 / 30.0,
		),
		("to{transform:rotate(1turn)}", "a transform moves", 7000.0 / 60.0),
		("from{width:0}to{width:100px}", "a width lays out", 7000.0 / 60.0),
		(
			"from{opacity:1;transform:none}to{opacity:.2;transform:translateX(9px)}",
			"one motion track makes it motion",
			7000.0 / 60.0,
		),
	];
	for (frames, what, expected) in rows {
		let sheet = format!("@keyframes k{{{frames}}}.a{{animation:k 2.4s linear infinite}}");
		let (mut doc, _) = doc_with(&sheet, &["a"]);
		doc.set_frame_policy(paced(Pace::Ambient));
		doc.update(0.0);
		assert!(!doc.update(110.0), "{what}");
		assert_eq!(doc.wake, Some(expected), "{what}");
	}
}

#[test]
fn paced_documents_leave_finite_transitions_answering_input_smooth() {
	let (mut doc, nodes) =
		doc_with(".t{opacity:0;transition:opacity 1s ease-in-out}.t.on{opacity:1}", &["t"]);
	doc.set_frame_policy(FramePolicy { interacting: true, ..paced(Pace::Saving) });
	doc.update(0.0);
	doc.add_class(nodes[0], "on");
	doc.update(10.0);
	doc.update(110.0);
	let before = computed_opacity(&doc, nodes[0]);
	assert!(doc.update(118.0), "answering input, a transition keeps the display's rate");
	assert_ne!(computed_opacity(&doc, nodes[0]), before);
}

#[test]
fn finite_transitions_away_from_input_follow_the_pace() {
	let sheet = ".t{opacity:0;width:0;transition:opacity 1s ease-in-out,width 1s ease-in-out}
		 .t.fade{opacity:1}.t.grow{width:100px}";
	let (mut doc, nodes) = doc_with(sheet, &["t"]);
	let width = |doc: &Document| doc.node(nodes[0]).style.computed.get(P::Width).clone();
	doc.set_frame_policy(paced(Pace::Ambient));
	doc.update(0.0);
	doc.add_class(nodes[0], "fade");
	doc.update(10.0);
	assert!(!doc.update(110.0), "a fade between ticks holds: no frame per refresh");
	assert_eq!(doc.wake, Some(4000.0 / 30.0), "woken on the next 30 Hz tick");
	let held = computed_opacity(&doc, nodes[0]);
	assert!(!doc.update(118.0));
	assert_eq!(computed_opacity(&doc, nodes[0]), held, "8 ms later it shows the same tick");
	doc.update(4000.0 / 30.0);
	assert_ne!(computed_opacity(&doc, nodes[0]), held, "the next tick moves it on");
	doc.update(1100.0);
	doc.update(1200.0);
	assert_eq!(computed_opacity(&doc, nodes[0]), Some(1.0), "it ends on its value");
	assert!(!doc.animating(), "and asks for nothing more");

	doc.add_class(nodes[0], "grow");
	doc.update(1210.0);
	assert!(!doc.update(1310.0), "motion between ticks holds");
	assert_eq!(doc.wake, Some(79_000.0 / 60.0), "woken on the next 60 Hz tick");
	let before = width(&doc);
	doc.update(79_000.0 / 60.0);
	assert_ne!(width(&doc), before, "the next tick moves it on");
}

#[test]
fn changing_the_pace_keeps_an_animations_phase() {
	let (mut doc, nodes) = doc_with(
		"@keyframes fade{from{opacity:0}to{opacity:1}}.f{animation:fade 1s linear infinite}",
		&["f"],
	);
	doc.set_frame_policy(paced(Pace::Ambient));
	doc.update(0.0);
	doc.update(230.0);
	assert_close(computed_opacity(&doc, nodes[0]), 0.2);
	doc.set_frame_policy(paced(Pace::Full));
	assert!(doc.update(240.0), "unpaced, every frame at once");
	assert_close(computed_opacity(&doc, nodes[0]), 0.24);
	doc.set_frame_policy(paced(Pace::Ambient));
	assert!(!doc.update(270.0));
	assert_close(computed_opacity(&doc, nodes[0]), 0.2667);
	assert_eq!(doc.wake, Some(9000.0 / 30.0));
}

/// A document with `sheet` and one `div.<class>` per class, appended to the
/// body in order.
fn doc_with(sheet: &str, classes: &[&str]) -> (Document, Vec<NodeId>) {
	let mut doc = Document::new();
	let errors = doc.add_sheet("test.css", sheet);
	assert!(errors.is_empty(), "{errors:?}");
	let body = doc.body();
	let nodes = classes
		.iter()
		.map(|class| {
			let node = doc.create(Tag::Div);
			doc.add_class(node, class);
			doc.append(body, node);
			node
		})
		.collect();
	(doc, nodes)
}

fn computed_opacity(doc: &Document, node: NodeId) -> Option<f32> {
	doc.node(node).style.computed.number(P::Opacity)
}

#[test]
fn animations_lists_transitions_keyframes_and_waapi_effects_of_attached_elements() {
	let (mut doc, nodes) = doc_with(
		"@keyframes spin{to{transform:rotate(1turn)}}
		 .t{opacity:0;transition:opacity 200ms linear 50ms}.t.on{opacity:1}
		 .k{animation:spin 1s ease-in 100ms 3 alternate both}",
		&["t", "k", "gone"],
	);
	let [t, k, gone] = nodes[..] else {
		unreachable!()
	};
	doc.update(0.0);
	doc.add_class(t, "on");
	doc.update(10.0);
	let frames = || vec![opacity_frame(0.0), opacity_frame(1.0)];
	let waapi = doc.animate(t, frames(), Timing { duration: 500.0, ..Timing::default() });
	doc.animate(gone, frames(), Timing { duration: 500.0, ..Timing::default() });
	doc.detach(gone);
	doc.update(20.0);

	let list = doc.animations();
	let kinds: Vec<_> = list.iter().map(|a| (a.node, a.kind.clone())).collect();
	assert_eq!(
		kinds,
		[
			(k, AnimKind::Css { name: "spin".into() }),
			(t, AnimKind::Transition { property: P::Opacity }),
			(t, AnimKind::Waapi),
		],
		"by start time; the detached element's animation is left out"
	);
	let css = &list[0];
	assert_eq!((css.start, css.current, css.end()), (0.0, 20.0, 3100.0));
	assert_eq!((css.timing.delay, css.timing.duration, css.timing.iterations), (100.0, 1000.0, 3.0));
	assert_eq!((css.timing.direction, css.timing.fill), (Direction::Alternate, Fill::Both));
	assert_eq!(css.easing, TimingFunction::EASE_IN);
	assert_eq!(css.properties, [P::Transform]);
	assert_eq!(css.state, AnimPlayState::Running);
	assert_eq!(css.progress, Some(0.0), "filling backwards during the delay");
	let transition = &list[1];
	assert_eq!((transition.start, transition.current), (10.0, 10.0));
	assert_eq!((transition.timing.delay, transition.timing.duration), (50.0, 200.0));
	assert_eq!(transition.easing, TimingFunction::Linear);
	assert_eq!(list[2].id, waapi);
	assert_eq!(list[2].properties, [P::Opacity]);
}

#[test]
fn pausing_and_seeking_a_css_transition_changes_its_value() {
	let (mut doc, nodes) =
		doc_with(".a{opacity:0;transition:opacity 100ms linear}.a.on{opacity:1}", &["a"]);
	let node = nodes[0];
	doc.update(0.0);
	doc.add_class(node, "on");
	doc.update(100.0);
	doc.update(150.0);
	assert_close(computed_opacity(&doc, node), 0.5);
	let id = doc.animations()[0].id;

	doc.anim_pause(id);
	assert!(!doc.update(190.0), "a paused transition needs no frames");
	assert_close(computed_opacity(&doc, node), 0.5);
	assert_eq!(doc.anim_state(id), Some(AnimPlayState::Paused));
	assert_eq!(doc.anim_current_time(id), Some(50.0));

	doc.anim_seek(id, 25.0);
	doc.update(200.0);
	assert_close(computed_opacity(&doc, node), 0.25);

	doc.anim_play(id);
	doc.update(250.0);
	assert_close(computed_opacity(&doc, node), 0.75);
	doc.update(300.0);
	assert_eq!(computed_opacity(&doc, node), Some(1.0));
	assert!(doc.animations().is_empty(), "a finished transition goes");
}

#[test]
fn a_css_animation_paused_through_the_api_ignores_its_play_state_and_cancels_to_idle() {
	let (mut doc, nodes) = doc_with(
		"@keyframes f{from{opacity:0}to{opacity:1}}
		 .k{opacity:1;animation:f 100ms linear}.k.hold{animation-play-state:paused}
		 .k.x{color:red}",
		&["k"],
	);
	let node = nodes[0];
	doc.update(0.0);
	doc.update(50.0);
	let id = doc.animations()[0].id;
	doc.anim_control_all(&[(id, AnimControl::Pause)]);
	doc.update(80.0);
	assert_close(computed_opacity(&doc, node), 0.5);
	doc.add_class(node, "hold");
	doc.update(85.0);
	doc.remove_class(node, "hold");
	doc.update(90.0);
	assert_close(computed_opacity(&doc, node), 0.5);
	assert_eq!(doc.anim_state(id), Some(AnimPlayState::Paused), "the API's pause wins");

	doc.anim_cancel(id);
	doc.update(95.0);
	assert_eq!(computed_opacity(&doc, node), Some(1.0));
	doc.add_class(node, "x");
	doc.update(100.0);
	assert!(doc.animations().is_empty(), "a restyle does not restart it");
	assert_eq!(doc.anim_state(id), None);

	doc.anim_seek(id, 30.0);
	doc.update(100.0);
	assert_close(computed_opacity(&doc, node), 0.3);
	assert_eq!(doc.anim_state(id), Some(AnimPlayState::Running), "seeking brings it back");
}

#[test]
fn a_kept_finished_transition_is_listed_and_replays() {
	let (mut doc, nodes) =
		doc_with(".a{opacity:0;transition:opacity 100ms linear}.a.on{opacity:1}", &["a"]);
	let node = nodes[0];
	doc.anim_retain_finished(true);
	doc.update(0.0);
	doc.add_class(node, "on");
	doc.update(100.0);
	doc.update(250.0);
	let list = doc.animations();
	assert_eq!(list.len(), 1, "kept after its finish");
	assert_eq!((list[0].state, list[0].current), (AnimPlayState::Finished, 100.0));
	assert_eq!(computed_opacity(&doc, node), Some(1.0));

	doc.anim_control_all(&[(list[0].id, AnimControl::Play)]);
	doc.update(250.0);
	assert_eq!(computed_opacity(&doc, node), Some(0.0), "replays from the start");
	doc.update(275.0);
	assert_close(computed_opacity(&doc, node), 0.25);
	doc.update(400.0);
	assert_eq!(computed_opacity(&doc, node), Some(1.0));
	assert_eq!(doc.animations().len(), 1, "kept again");

	doc.anim_retain_finished(false);
	assert!(doc.animations().is_empty());
}

#[test]
fn scroll_timeline_progress_maps_the_range_onto_the_active_interval() {
	use super::scroll_timeline::{progress, span};
	assert_eq!(progress(0.0, 0.0, 100.0), 0.0);
	assert_eq!(progress(25.0, 0.0, 100.0), 0.25);
	assert_eq!(progress(150.0, 100.0, 300.0), 0.25, "offsets count from the range's start");
	assert_eq!(progress(-10.0, 0.0, 100.0), -0.1, "before the range");
	assert_eq!(progress(300.0, 0.0, 100.0), 3.0, "past the range");
	assert_eq!(progress(4.0, 8.0, 8.0), f64::NEG_INFINITY, "an empty range: before its start");
	assert_eq!(progress(8.0, 8.0, 8.0), f64::INFINITY, "an empty range: at it, after");
	let timing =
		|duration, delay, iterations| Timing { duration, delay, iterations, ..Timing::default() };
	assert_eq!(span(&timing(1000.0, 0.0, 1.0)), 1000.0);
	assert_eq!(span(&timing(1000.0, 500.0, 2.0)), 2500.0, "delay and iterations included");
	assert_eq!(span(&timing(400.0, 0.0, f64::INFINITY)), 400.0, "endless: the first iteration");
}

/// A 100px scroller of `content`px content named `--pane` and scoped on
/// `<body>`, a bar beside it fading in over its first 100px of scroll, and
/// `extra` rules; laid out at 0 ms. Returns the document, the scroller,
/// its content and the bar.
fn scroll_doc(content: u32, extra: &str) -> (Document, NodeId, NodeId, NodeId) {
	let sheet = format!(
		"html,body{{margin:0}}body{{timeline-scope:--pane}}.s{{height:100px;overflow-y:auto;\
		 scroll-timeline-name:--pane}}.c{{height:{content}px}}@keyframes \
		 edge{{from{{opacity:0}}to{{opacity:1}}}}.bar{{height:10px;animation:edge linear \
		 both;animation-timeline:--pane;animation-range:0 100px}}{extra}"
	);
	let (mut doc, nodes) = doc_with(&sheet, &["bar", "s"]);
	let [bar, s] = nodes[..] else { unreachable!() };
	let c = doc.create(Tag::Div);
	doc.add_class(c, "c");
	doc.append(s, c);
	doc.update(0.0);
	(doc, s, c, bar)
}

#[test]
fn a_named_scroll_timeline_drives_an_animation_through_its_scope_without_frames() {
	let (mut doc, s, _, bar) = scroll_doc(400, "");
	assert_eq!(computed_opacity(&doc, bar), Some(0.0), "at rest: the range's start");
	assert!(!doc.animating(), "a scroll timeline needs no frames");

	doc.scroll_to(s, 0.0, 50.0, crate::ScrollBehavior::Instant);
	doc.update(16.0);
	assert_close(computed_opacity(&doc, bar), 0.5);
	assert!(!doc.animating(), "the scroll moved it within this frame, asking for no other");

	doc.scroll_to(s, 0.0, 300.0, crate::ScrollBehavior::Instant);
	doc.update(32.0);
	assert_eq!(computed_opacity(&doc, bar), Some(1.0), "past the range: filled forwards");

	doc.update(5000.0);
	assert_eq!(computed_opacity(&doc, bar), Some(1.0), "time alone moves nothing");
	doc.scroll_to(s, 0.0, 25.0, crate::ScrollBehavior::Instant);
	doc.update(5016.0);
	assert_close(computed_opacity(&doc, bar), 0.25);
}

#[test]
fn a_scroll_timeline_with_nothing_to_scroll_is_inactive() {
	let (doc, _, _, bar) = scroll_doc(50, "");
	assert_eq!(computed_opacity(&doc, bar), Some(1.0), "no effect: the base opacity");
}

#[test]
fn a_hidden_name_or_a_name_out_of_scope_is_inactive() {
	let (doc, _, _, bar) = scroll_doc(400, "body{timeline-scope:none}");
	assert_eq!(computed_opacity(&doc, bar), Some(1.0), "a sibling's name is out of reach");
}

#[test]
fn anonymous_scroll_timelines_follow_the_nearest_scroller_or_their_own() {
	let (mut doc, s, c, _) = scroll_doc(
		400,
		".c{animation:edge linear both;animation-timeline:scroll()}.s{animation:edge linear \
		 both;animation-timeline:scroll(self block);animation-range:50% 100%}",
	);
	assert_eq!(computed_opacity(&doc, c), Some(0.0));
	assert_eq!(computed_opacity(&doc, s), Some(0.0));
	doc.scroll_to(s, 0.0, 150.0, crate::ScrollBehavior::Instant);
	doc.update(16.0);
	assert_close(computed_opacity(&doc, c), 0.5);
	assert_eq!(computed_opacity(&doc, s), Some(0.0), "at the start of its range");
	doc.scroll_to(s, 0.0, 225.0, crate::ScrollBehavior::Instant);
	doc.update(32.0);
	assert_close(computed_opacity(&doc, c), 0.75);
	assert_close(computed_opacity(&doc, s), 0.5);
}

#[test]
fn switching_a_scroll_driven_animation_to_the_document_timeline_runs_on_from_the_scroll() {
	let (mut doc, s, _, bar) =
		scroll_doc(400, ".bar.timed{animation-timeline:auto;animation-duration:1000ms}");
	doc.scroll_to(s, 0.0, 50.0, crate::ScrollBehavior::Instant);
	doc.update(16.0);
	assert_close(computed_opacity(&doc, bar), 0.5);
	doc.add_class(bar, "timed");
	assert!(doc.update(32.0), "back on time, it runs");
	assert_close(computed_opacity(&doc, bar), 0.5);
	doc.update(282.0);
	assert_close(computed_opacity(&doc, bar), 0.75);
}

#[test]
fn reduced_motion_jumps_travel_transitions_and_shortens_fades() {
	let mut h = Harness::new("");
	h.doc.reduced_motion = true;
	let t = "transform 1s linear, opacity 1s linear";
	h.restyle(style(&[(P::Transition, t), (P::Transform, "none"), (P::Opacity, "0")]));
	h.restyle(style(&[(P::Transition, t), (P::Transform, "translateX(40px)"), (P::Opacity, "1")]));
	assert_eq!(h.value(P::Transform), None, "the transform applies at once");
	assert_eq!(h.opacity(), Some(0.0), "the fade still runs");
	assert!(h.at(75.0));
	assert_close(h.opacity(), 0.5);
	assert!(!h.at(150.0), "a reduced fade lasts at most 150 ms");
	assert_eq!(h.opacity(), None);
}

#[test]
fn reduced_motion_jumps_folds_gaps_and_drawn_strokes_that_ease_otherwise() {
	for (property, from, to) in [
		(P::GridTemplateRows, "0fr", "1fr"),
		(P::GridTemplateColumns, "0fr", "1fr"),
		(P::RowGap, "0px", "8px"),
		(P::ColumnGap, "0px", "8px"),
		(P::FlexBasis, "0px", "40px"),
		(P::StrokeDasharray, "0 100", "60 100"),
		(P::StrokeDashoffset, "8px", "0px"),
	] {
		for reduced in [false, true] {
			let mut h = Harness::new("");
			h.doc.reduced_motion = reduced;
			let t = "all 1s linear";
			h.restyle(style(&[(P::Transition, t), (property, from)]));
			h.restyle(style(&[(P::Transition, t), (property, to)]));
			assert_eq!(h.value(property).is_none(), reduced, "{from} to {to}, reduced {reduced}");
		}
	}
}

#[test]
fn reduced_motion_holds_keyframe_travel_where_it_rests() {
	let mut h = Harness::new(
		"@keyframes pop { from { opacity: 0; transform: translateY(8px) } to { opacity: 1; \
		 transform: translateY(2px) } }",
	);
	h.doc.reduced_motion = true;
	h.restyle(style(&[(P::Animation, "pop 1s linear both")]));
	let end = css::parse_value(P::Transform, "translateY(2px)").expect("valid");
	assert_eq!(h.value(P::Transform), Some(end.clone()), "no travel: the end at once");
	assert_eq!(h.opacity(), Some(0.0));
	h.at(75.0);
	assert_close(h.opacity(), 0.5);
	assert_eq!(h.value(P::Transform), Some(end));
	assert!(!h.at(150.0));
	assert_close(h.opacity(), 1.0);
}

#[test]
fn reduced_motion_reduces_animate_but_not_animate_exact() {
	let mut h = Harness::new("");
	h.doc.reduced_motion = true;
	let frames = || {
		vec![
			opacity_frame(0.0),
			opacity_frame(1.0).set(P::Translate, css::Transform::translate_x(Length::Px(100.0))),
		]
	};
	let timing = Timing { duration: 1000.0, fill: Fill::Both, ..Timing::default() };
	let reduced = h.animate(frames(), timing);
	assert_eq!(h.doc.anim_duration(reduced), Some(150.0));
	let exact = h.doc.animate_exact(h.node, frames(), timing);
	assert_eq!(h.doc.anim_duration(exact), Some(1000.0), "the caller chose its own form");
	let mut springy =
		Timing { easing: TimingFunction::Spring { duration: 0.5, bounce: 0.3 }, ..Timing::default() };
	super::effect::reduce_timing(&mut springy);
	assert_eq!(springy.easing, TimingFunction::Spring { duration: 0.5, bounce: 0.0 });
}

#[test]
fn reduced_motion_leaves_scroll_driven_animations_alone() {
	#[expect(clippy::literal_string_with_formatting_args, reason = "CSS braces")]
	let sheet = "html,body{margin:0}body{timeline-scope:--pane}.s{height:100px;overflow-y:auto;\
	             scroll-timeline-name:--pane}.c{height:400px}@keyframes \
	             slide{from{opacity:0;translate:100px}to{opacity:1;translate:0px}}.bar{height:10px;\
	             animation:slide linear both;animation-timeline:--pane;animation-range:0 100px}";
	let (mut doc, nodes) = doc_with(sheet, &["bar", "s"]);
	let [bar, s] = nodes[..] else { unreachable!() };
	doc.reduced_motion = true;
	let c = doc.create(Tag::Div);
	doc.add_class(c, "c");
	doc.append(s, c);
	doc.update(0.0);
	let effect = &doc.nodes[bar].anim.effects()[0];
	assert!(effect.scroll.is_some() && !effect.reduced, "scroll-driven: as authored");
	assert!(
		effect
			.tracks
			.iter()
			.all(|t| t.frames.len() == 2 && t.frames[0].value != t.frames[1].value)
	);
	doc.scroll_to(s, 0.0, 50.0, crate::ScrollBehavior::Instant);
	doc.update(16.0);
	assert_close(computed_opacity(&doc, bar), 0.5);
}

/// A `div` with `id` and `class` (either may be empty) appended to `parent`.
fn phone_el(doc: &mut Document, parent: NodeId, id: Option<&'static str>, class: &str) -> NodeId {
	let node = doc.create(Tag::Div);
	if let Some(id) = id {
		doc.set_attr(node, "id", id);
	}
	if !class.is_empty() {
		doc.add_class(node, class);
	}
	doc.append(parent, node);
	node
}

/// The phone shell's scroll edge: the window card scopes `--ph-edge`, its
/// top bar's `::after` fades in over the first 24px of the focused pane's
/// scroller, which alone names the timeline (a pane that isn't focused, and
/// scrollers nested in the named one, don't). Returns the document, the
/// focused scroller, the nested one and the top bar.
fn phone_doc() -> (Document, NodeId, NodeId, NodeId) {
	let mut doc = Document::new();
	#[expect(clippy::literal_string_with_formatting_args, reason = "CSS braces")]
	let errors = doc.add_sheet(
		"phone.css",
		"html,body{margin:0}#win{timeline-scope:--ph-edge}#top{height:52px}#top::after{content:'';\
		 display:block;height:16px;opacity:0;animation:phEdge linear \
		 both;animation-timeline:--ph-edge;animation-range:0px 24px}@keyframes \
		 phEdge{from{opacity:0}to{opacity:1}}.scroll{height:200px;overflow-y:auto}.tall{height:\
		 800px}.inner{height:60px}#panel .pane.on .scroll:not(.scroll \
		 .scroll){scroll-timeline-name:--ph-edge}",
	);
	assert!(errors.is_empty(), "{errors:?}");
	let body = doc.body();
	let win = phone_el(&mut doc, body, Some("win"), "");
	let top = phone_el(&mut doc, win, Some("top"), "");
	let panel = phone_el(&mut doc, win, Some("panel"), "");
	let mut scrollers = Vec::new();
	for class in ["pane", "pane on"] {
		let pane = phone_el(&mut doc, panel, None, "");
		for c in class.split(' ') {
			doc.add_class(pane, c);
		}
		let s = phone_el(&mut doc, pane, None, "scroll");
		let tall = phone_el(&mut doc, s, None, "tall");
		let inner = phone_el(&mut doc, tall, None, "scroll");
		phone_el(&mut doc, inner, None, "inner");
		phone_el(&mut doc, inner, None, "tall");
		scrollers.push((s, inner));
	}
	doc.update(0.0);
	let (s, inner) = scrollers[1];
	(doc, s, inner, top)
}

/// The opacity the top bar's `::after` computes to.
fn edge_opacity(doc: &Document, top: NodeId) -> Option<f32> {
	let after = doc
		.node(top)
		.children
		.iter()
		.copied()
		.find(|&c| doc.node(c).pseudo.is_some())
		.expect("the ::after");
	computed_opacity(doc, after)
}

#[test]
fn the_phone_top_bar_edge_follows_the_focused_pane_through_the_window_scope() {
	let (mut doc, s, inner, top) = phone_doc();
	assert_eq!(edge_opacity(&doc, top), Some(0.0), "at rest the edge is hidden");

	// A host skips the flush of a frame with no style or layout work: a
	// scroll alone must make one, or the edge never follows.
	doc.update(16.0);
	assert!(!doc.needs_flush());
	doc.scroll_to(s, 0.0, 12.0, crate::ScrollBehavior::Instant);
	assert!(doc.needs_flush(), "a scroll under a scroll timeline is flush work");
	doc.update(32.0);
	assert_close(edge_opacity(&doc, top), 0.5);
	assert!(!doc.needs_flush());

	doc.scroll_to(s, 0.0, 100.0, crate::ScrollBehavior::Instant);
	doc.update(48.0);
	assert_eq!(edge_opacity(&doc, top), Some(1.0));

	doc.scroll_to(inner, 0.0, 300.0, crate::ScrollBehavior::Instant);
	doc.scroll_to(s, 0.0, 6.0, crate::ScrollBehavior::Instant);
	doc.update(64.0);
	assert_close(edge_opacity(&doc, top), 0.25);
}

#[test]
fn two_names_in_one_scope_make_the_phone_edge_inactive() {
	let (mut doc, s, _, top) = phone_doc();
	let errors = doc.add_sheet("collide.css", ".scroll .scroll{scroll-timeline-name:--ph-edge}");
	assert!(errors.is_empty(), "{errors:?}");
	doc.scroll_to(s, 0.0, 100.0, crate::ScrollBehavior::Instant);
	doc.update(16.0);
	assert_eq!(edge_opacity(&doc, top), Some(0.0), "ambiguous: inactive, the base opacity shows");
}

#[test]
fn a_view_scrolling_by_itself_drives_a_timeline_through_its_reported_position() {
	let (mut doc, s, _, top) = phone_doc();
	// The terminal grid's root: no overflow of its own, its scrollback is
	// the grid's.
	let errors = doc.add_sheet("tv.css", ".scroll{overflow:visible;height:auto}");
	assert!(errors.is_empty(), "{errors:?}");
	doc.update(16.0);
	assert_eq!(edge_opacity(&doc, top), Some(0.0), "not a scroll container: inactive");
	let v = crate::gfx::Vec2::new;
	doc.set_timeline_scroll(s, Some((v(0.0, 18.0), v(0.0, 400.0))));
	assert!(doc.needs_flush());
	doc.update(32.0);
	assert_close(edge_opacity(&doc, top), 0.75);
	doc.set_timeline_scroll(s, Some((v(0.0, 0.0), v(0.0, 0.0))));
	doc.update(48.0);
	assert_eq!(edge_opacity(&doc, top), Some(0.0), "nothing to scroll back to: inactive");
}

/// A reveal starts the CSS animations of the elements it shows and leaves
/// the ones still hidden elsewhere as they were: each would otherwise take a
/// starting-style cascade and an effect update on every reveal anywhere.
#[test]
fn a_reveal_updates_only_the_pending_animations_it_shows() {
	let (mut doc, panes) = doc_with(
		"@keyframes fade{from{opacity:0}to{opacity:1}}
		 .off{display:none}
		 .spin{animation:fade 1s linear infinite}",
		&["off", "off"],
	);
	let [kept, shown] = panes[..] else {
		unreachable!()
	};
	let spin = |doc: &mut Document, pane: NodeId| {
		let node = doc.create(Tag::Div);
		doc.add_class(node, "spin");
		doc.append(pane, node);
		node
	};
	let hidden: Vec<NodeId> = (0..32).map(|_| spin(&mut doc, kept)).collect();
	let revealed = spin(&mut doc, shown);
	doc.update(0.0);
	assert!(doc.anim.pending.contains(revealed));
	let epochs = |doc: &Document| -> Vec<u64> {
		hidden
			.iter()
			.map(|&node| doc.node(node).anim.tracks_epoch)
			.collect()
	};
	let before = epochs(&doc);

	let checks = doc.anim.reveal_checks;
	doc.remove_class(shown, "off");
	doc.update(100.0);
	assert!(!doc.anim.pending.contains(revealed), "the reveal starts its animation");
	assert!(!doc.node(revealed).anim.is_empty());
	assert_eq!(epochs(&doc), before, "the elements still hidden are not updated");
	assert_eq!(doc.anim.reveal_checks - checks, 1, "nor looked at");
	assert!(hidden.iter().all(|&node| doc.anim.pending.contains(node)));

	doc.remove_class(kept, "off");
	doc.update(200.0);
	assert!(hidden.iter().all(|&node| !doc.node(node).anim.is_empty()));
}

/// An element waiting on a `display: none` pane inside another starts with
/// whichever of the two shows last.
#[test]
fn a_pending_animation_starts_once_every_pane_hiding_it_shows() {
	for inner_first in [true, false] {
		let (mut doc, panes) = doc_with(
			"@keyframes fade{from{opacity:0}to{opacity:1}}
			 .off{display:none}
			 .spin{animation:fade 1s linear infinite}",
			&["off"],
		);
		let outer = panes[0];
		let inner = doc.create(Tag::Div);
		doc.add_class(inner, "off");
		doc.append(outer, inner);
		let spin = doc.create(Tag::Div);
		doc.add_class(spin, "spin");
		doc.append(inner, spin);
		doc.update(0.0);
		let (first, last) = if inner_first {
			(inner, outer)
		} else {
			(outer, inner)
		};
		doc.remove_class(first, "off");
		doc.update(100.0);
		assert!(doc.node(spin).anim.is_empty(), "still hidden, inner first: {inner_first}");
		doc.remove_class(last, "off");
		doc.update(200.0);
		assert!(!doc.node(spin).anim.is_empty(), "shown, inner first: {inner_first}");
	}
}

/// Moving an element out of a hidden pane without disconnecting it reveals
/// it, though no element's `display` changed.
#[test]
fn a_pending_animation_starts_when_lifted_out_of_a_hidden_pane() {
	let (mut doc, panes) = doc_with(
		"@keyframes fade{from{opacity:0}to{opacity:1}}
		 .off{display:none}
		 .spin{animation:fade 1s linear infinite}",
		&["off", "on"],
	);
	let row = doc.create(Tag::Div);
	let spin = doc.create(Tag::Div);
	doc.add_class(spin, "spin");
	doc.append(row, spin);
	doc.append(panes[0], row);
	doc.update(0.0);
	assert!(doc.node(spin).anim.is_empty());
	doc.lift(row);
	doc.append(panes[1], row);
	doc.update(16.0);
	doc.update(32.0);
	assert!(!doc.node(spin).anim.is_empty());
}
