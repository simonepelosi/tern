use crate::{
	Error,
	draw::{self, Fill, Item, Shape},
	geom::{P, Seg},
	interp::{Ctx, Interp, list_items},
	render,
	style::{CM, Ink},
};

/// Runs picture body `src`; the interpreter after it.
fn run(src: &str) -> Interp {
	let mut interp = Interp::new(None).unwrap();
	interp.run(&crate::scan::strip_comments(src)).unwrap();
	interp
}

/// The shapes `src` draws, in order, clipped ones included.
fn shapes(src: &str) -> Vec<Shape> {
	fn walk(items: Vec<Item>, out: &mut Vec<Shape>) {
		for item in items {
			match item {
				Item::Shape(s) => out.push(s),
				Item::Clip { items, .. } => walk(items, out),
				Item::Text(_) => {},
			}
		}
	}
	let mut out = Vec::new();
	walk(run(src).finish(), &mut out);
	out
}

/// The end points of `segs`' segments.
fn points(segs: &[Seg]) -> Vec<P> {
	segs
		.iter()
		.filter_map(|s| match *s {
			Seg::Move(p) | Seg::Line(p) | Seg::Cubic(_, _, p) => Some(p),
			Seg::Close => None,
		})
		.collect()
}

#[track_caller]
fn near(a: P, b: P) {
	assert!(a.distance(b) < 1e-6, "{a:?} != {b:?}");
}

/// A point in centimeters, as canvas points.
fn cm(x: f64, y: f64) -> P {
	P::new(x * CM, y * CM)
}

#[test]
fn lines_stop_at_node_borders() {
	let s = shapes(
		r"\node[draw, circle, minimum size=2cm] (a) at (0,0) {};
		\node[draw, minimum size=2cm] (b) at (4,0) {};
		\draw (a) -- (b);",
	);
	let line = points(&s[2].segs);
	near(line[0], cm(1.0, 0.0));
	near(line[1], cm(3.0, 0.0));
}

#[test]
fn anchors_and_corners_resolve() {
	let i = run(r"\node[minimum width=2cm, minimum height=1cm] (a) at (1,1) {};");
	let ctx = Ctx::default();
	near(i.target("a.north east", &ctx).unwrap().p, cm(2.0, 1.5));
	near(i.target("a.south", &ctx).unwrap().p, cm(1.0, 0.5));
	near(i.target("a.west |- 0,3", &ctx).unwrap().p, cm(0.0, 3.0));
	near(i.target("$(a)!0.5!(3,1)$", &ctx).unwrap().p, cm(2.0, 1.0));
	near(i.target("$(0,0)!1cm!(0,5)$", &ctx).unwrap().p, cm(0.0, 1.0));
	near(i.target("$2*(1,0) - (0,1)$", &ctx).unwrap().p, cm(2.0, -1.0));
	near(i.target("90:2", &ctx).unwrap().p, cm(0.0, 2.0));
	near(
		i.target("intersection of 0,0--2,2 and 0,2--2,0", &ctx)
			.unwrap()
			.p,
		cm(1.0, 1.0),
	);
}

#[test]
fn single_plus_keeps_the_reference_double_plus_moves_it() {
	let s = shapes(r"\draw (0,0) -- +(1,0) -- +(0,1); \draw (0,0) -- ++(1,0) -- ++(0,1);");
	let single = points(&s[0].segs);
	near(single[2], cm(0.0, 1.0));
	let double = points(&s[1].segs);
	near(double[2], cm(1.0, 1.0));
}

#[test]
fn arcs_end_where_their_angles_say() {
	let s = shapes(r"\draw (1,0) arc (0:90:1);");
	near(*points(&s[0].segs).last().unwrap(), cm(0.0, 1.0));
	let s = shapes(r"\draw (2,0) arc [start angle=0, delta angle=-90, radius=1];");
	near(*points(&s[0].segs).last().unwrap(), cm(1.0, -1.0));
}

#[test]
fn arc_limits_apply_to_the_sweep_not_the_start_angle() {
	for src in [
		r"\draw (1,0) arc (7200:10800:1);",
		r"\draw (1,0) arc [end angle=0, delta angle=-3600, radius=1];",
	] {
		let s = shapes(src);
		let ends = points(&s[0].segs);
		assert_eq!(ends.len(), 41);
		near(ends[40], cm(1.0, 0.0));
	}
}

#[test]
fn excessive_arc_sweeps_are_syntax_errors() {
	for src in [
		r"\draw (0,0) arc (0:3601:1);",
		r"\draw (0,0) arc (0:-1e20:1);",
		r"\draw (0,0) arc [start angle=0, delta angle=3601, radius=1];",
		r"\draw (0,0) arc [end angle=0, delta angle=-3601, radius=1];",
		r"\draw (0,0) arc [start angle=1e308, delta angle=1e308, radius=1];",
	] {
		assert!(matches!(render(src), Err(Error::Syntax { .. })), "{src}");
	}
}

#[test]
fn transformations_move_paths_but_not_node_text_size() {
	let s = shapes(r"\begin{scope}[shift={(1,1)}, scale=2] \draw (0,0) -- (1,0); \end{scope}");
	let line = points(&s[0].segs);
	near(line[0], cm(1.0, 1.0));
	near(line[1], cm(3.0, 1.0));
	let size = |src: &str| match &run(src).finish()[..] {
		[Item::Text(t)] => t.ex.length(),
		other => panic!("{other:?}"),
	};
	assert_eq!(size(r"\node {x};"), size(r"\begin{scope}[scale=3] \node {x}; \end{scope}"));
	assert!(size(r"\node[scale=2] {x};") > size(r"\node {x};") * 1.9);
}

#[test]
fn foreach_ranges_pairs_and_counters() {
	assert_eq!(list_items("1,3,...,9").unwrap(), ["1", "3", "5", "7", "9"]);
	assert_eq!(list_items("0,...,-2").unwrap(), ["0", "-1", "-2"]);
	assert_eq!(list_items("0,0.1,...,0.3").unwrap(), ["0", "0.1", "0.2", "0.3"]);
	assert_eq!(list_items("a,...,c").unwrap(), ["a", "b", "c"]);
	assert!(list_items("1,...,100000").is_err());
	let s = shapes(r"\foreach \x/\y [count=\i] in {1/2, 3/4} \draw (\x,\y) -- (\i,0);");
	assert_eq!(s.len(), 2);
	near(points(&s[1].segs)[0], cm(3.0, 4.0));
	near(points(&s[1].segs)[1], cm(2.0, 0.0));
	let s = shapes(r"\foreach \x in {0,1} { \foreach \y in {0,1} \fill (\x,\y) circle (1pt); }");
	assert_eq!(s.len(), 4);
}

#[test]
fn macros_and_styles_expand() {
	let s = shapes(
		r"\pgfmathsetmacro{\r}{2*sqrt(4)}
		\def\c{red}
		\tikzset{line/.style={draw=#1, thick}, line/.default=blue}
		\path[line=\c] (0,0) -- (\r,0);
		\path[line] (0,0) -- (1,0);",
	);
	near(points(&s[0].segs)[1], cm(4.0, 0.0));
	let stroke = |s: &Shape| s.stroke.as_ref().map(|st| (st.ink, st.width));
	assert_eq!(stroke(&s[0]), Some((Ink::parse("red", &[]).unwrap(), 0.8)));
	assert_eq!(stroke(&s[1]), Some((Ink::parse("blue", &[]).unwrap(), 0.8)));
}

#[test]
fn labels_and_pins_share_the_nesting_limit() {
	let labels = shapes(
		r"\tikzset{every label/.style={draw}}
		\node[label={[pin=above:B]above:A},label=below:C] {};",
	);
	assert_eq!(labels.len(), 3);

	// A finite chain exercises the same node-to-label recursion as a
	// self-referencing `every label`, even without the depth guard.
	let mut opts = "pin=above:B".to_owned();
	for _ in 0..32 {
		opts = format!("label={{[{opts}]above:A}}");
	}
	let src = format!(r"\tikzset{{every label/.style={{draw}}}}\node[{opts}] {{}};");
	assert!(matches!(render(&src), Err(Error::Syntax { .. })));
}

#[test]
fn black_is_the_theme_text_color() {
	let s = shapes(r"\draw (0,0) -- (1,0); \fill[black!30] (0,0) circle (1);");
	assert_eq!(s[0].stroke.as_ref().unwrap().ink, Ink::FG);
	assert!(matches!(s[1].fill, Some(Fill::Ink(Ink::Fg(a), _)) if (a - 0.3).abs() < 1e-6));
}

#[test]
fn arrow_tips_resolve_late_and_shorten_the_line() {
	let s = shapes(r"\draw[->, >=latex] (0,0) -- (1,0);");
	assert_eq!(s.len(), 2, "line and its tip");
	let end = points(&s[0].segs)[1];
	assert!(end.x < CM - 1.0, "the line stops inside the tip: {end:?}");
	assert!(s[1].fill.is_some(), "latex tips are filled");
	assert_eq!(shapes(r"\draw[->] (0,0) -- (1,0) -- cycle;").len(), 1, "closed paths take no tips");
}

#[test]
fn rounded_corners_round_only_joins() {
	let s = shapes(r"\draw[rounded corners] (0,0) -- (1,0) -- (1,1);");
	let segs = &s[0].segs;
	assert!(matches!(segs[0], Seg::Move(p) if p == P::ZERO), "open ends stay sharp");
	assert_eq!(segs.iter().filter(|s| matches!(s, Seg::Cubic(..))).count(), 1);
	let s = shapes(r"\draw[rounded corners] (0,0) rectangle (1,1);");
	assert_eq!(
		s[0]
			.segs
			.iter()
			.filter(|s| matches!(s, Seg::Cubic(..)))
			.count(),
		4
	);
}

#[test]
fn clips_cut_the_bounds() {
	let items = run(r"\clip (0,0) rectangle (1,1); \fill (0,0) circle (5);").finish();
	assert!(matches!(&items[..], [Item::Clip { .. }]));
	let b = draw::bounds(&items);
	near(b.min, P::ZERO);
	near(b.max, cm(1.0, 1.0));
}

#[test]
fn curve_bounds_are_tight() {
	let items = run(r"\fill (0,0) .. controls (0,2) and (1,2) .. (1,0);").finish();
	// The curve peaks at 3/4 of its control height.
	assert!((draw::bounds(&items).max.y - 1.5 * CM).abs() < 1e-6);
}

#[test]
fn positioning_places_beside_and_names_nodes() {
	let i = run(
		r"\node[minimum size=1cm, inner sep=0] (a) {};
		\node[minimum size=1cm, inner sep=0, right=2cm of a] (b) {};
		\node[minimum size=1cm, below of=a] (c) {};",
	);
	let ctx = Ctx::default();
	near(i.target("b.west", &ctx).unwrap().p, cm(2.5, 0.0));
	near(i.target("c", &ctx).unwrap().p, cm(0.0, -1.0));
}

#[test]
fn render_reads_documents_and_reports_what_it_cannot_draw() {
	let doc = r"\documentclass{standalone}
		\usepackage{tikz} % comment with } brace
		\begin{document}
		\begin{tikzpicture}[scale=2]
		\draw (0,0) -- (1,1); % a comment
		\end{tikzpicture}
		\end{document}";
	let svg = render(doc).unwrap();
	assert!(svg.starts_with("<svg") && svg.contains("currentColor"), "{svg}");
	assert_eq!(render(r"\usetikzlibrary{calc}"), Err(Error::Empty));
	assert_eq!(
		render(r"\begin{tikzpicture}\begin{axis}\addplot {x};\end{axis}\end{tikzpicture}"),
		Err(Error::Unsupported("axis")),
	);
	assert!(matches!(render(r"\draw (0,0) -- (1,"), Err(Error::Syntax { .. })));
	assert!(render(r"\foreach \x in {1,...,30000} \draw (0,0) -- (\x,0);").is_err());
}

#[test]
fn huge_grid_span_is_rejected_without_wrapping() {
	for src in [
		r"\draw (0,0) grid (1,1e20);",
		r"\draw (0,0) grid (1e20,1);",
		r"\draw (0,0) grid (999,1000);",
	] {
		assert!(matches!(render(src), Err(Error::Syntax { what: "grid too fine", .. })), "{src}");
	}
	assert!(render(r"\draw (0,0) grid (998,1000);").is_ok());
}

#[test]
fn plots_sample_their_domain() {
	let s = shapes(r"\draw[domain=0:2, samples=3] plot (\x, {\x*\x});");
	let pts = points(&s[0].segs);
	assert_eq!(pts.len(), 3);
	near(pts[2], cm(2.0, 4.0));
	let s = shapes(r"\draw plot[mark=*] coordinates {(0,0) (1,1)};");
	assert_eq!(s.len(), 3, "the line and a mark per point");
}
