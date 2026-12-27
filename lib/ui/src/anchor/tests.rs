//! Scroll anchoring over laid-out documents.

use crate::{Document, NodeId, ScrollBehavior, ScrollBlock, Tag};

/// A 300px scroller of fifty 40px rows: `(doc, scroller, rows)`.
fn list() -> (Document, NodeId, Vec<NodeId>) {
	let mut d = Document::new();
	let errors = d.add_sheet(
		"t.css",
		"html,body{margin:0}.s{overflow:auto;height:300px}.r{height:40px}.big{height:200px}",
	);
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let s = d.create(Tag::Div);
	d.add_class(s, "s");
	d.append(body, s);
	let rows = (0..50)
		.map(|_| {
			let r = d.create(Tag::Div);
			d.add_class(r, "r");
			d.append(s, r);
			r
		})
		.collect();
	d.flush();
	(d, s, rows)
}

/// Inserts a 200px box before `rows[0]`.
fn grow_above(d: &mut Document, s: NodeId, rows: &[NodeId]) {
	let big = d.create(Tag::Div);
	d.add_class(big, "big");
	d.insert_before(s, big, Some(rows[0]));
}

/// The top of `el` in `s`'s scrollport.
fn shown_at(d: &Document, s: NodeId, el: NodeId) -> f32 {
	d.offset_in(el, s)[1] - d.node(s).scroll[1]
}

#[test]
fn content_growing_above_the_scrollport_leaves_what_shows_in_place() {
	let (mut d, s, rows) = list();
	d.scroll_to(s, 0.0, 1000.0, ScrollBehavior::Instant);
	d.flush();
	assert_eq!(shown_at(&d, s, rows[25]), 0.0);
	grow_above(&mut d, s, &rows);
	d.flush();
	assert_eq!(d.node(s).scroll[1], 1200.0);
	assert_eq!(shown_at(&d, s, rows[25]), 0.0);
}

#[test]
fn content_growing_inside_a_committed_virtual_item_keeps_its_paragraph() {
	let (mut d, s, rows) = list();
	let item = d.create(Tag::Div);
	d.insert_before(s, item, Some(rows[0]));
	for &row in &rows {
		d.append(item, row);
	}
	d.sync_items(s, crate::ItemSelection::Mount, [(1, 0)], |_, _| 2000.0);
	d.set_mounted_items(s, 0, &[item]);
	d.flush();
	d.scroll_to(s, 0.0, 1000.0, ScrollBehavior::Instant);
	d.flush();
	assert_eq!(shown_at(&d, s, rows[25]), 0.0);

	grow_above(&mut d, item, &rows);
	d.flush();

	assert_eq!(d.node(s).scroll[1], 1200.0);
	assert_eq!(shown_at(&d, s, rows[25]), 0.0, "the paragraph, not only its item, stays put");
}

#[test]
fn content_growing_inside_a_box_that_clips_but_fits_leaves_what_shows_in_place() {
	// A disclosure body clipping for its animation, holding all it shows.
	let mut d = Document::new();
	let errors = d.add_sheet(
		"t.css",
		"html,body{margin:0}.s{overflow:auto;height:300px}.clip{overflow:hidden}.r{height:40px}.\
		 big{height:200px}",
	);
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let s = d.create(Tag::Div);
	d.add_class(s, "s");
	d.append(body, s);
	let clip = d.create(Tag::Div);
	d.add_class(clip, "clip");
	d.append(s, clip);
	let rows: Vec<NodeId> = (0..50)
		.map(|_| {
			let r = d.create(Tag::Div);
			d.add_class(r, "r");
			d.append(clip, r);
			r
		})
		.collect();
	d.flush();
	d.scroll_to(s, 0.0, 1000.0, ScrollBehavior::Instant);
	d.flush();
	grow_above(&mut d, clip, &rows);
	d.flush();
	assert_eq!(shown_at(&d, s, rows[25]), 0.0);
}

#[test]
fn a_layout_batch_keeps_the_reading_position_while_rows_are_hidden() {
	// The line reaches zero, goes above it, or loses its row briefly.
	for (hidden, gap) in [(5, ""), (5, "margin-bottom:15px"), (6, "")] {
		let (mut d, s, rows) = list();
		d.set_style(rows[4], gap);
		d.scroll_to(s, 0.0, 200.0, ScrollBehavior::Instant);
		d.flush();
		d.begin_layout_batch();
		for &row in &rows[..hidden] {
			d.set_style(row, "display:none");
		}
		d.flush();
		if hidden == 5 {
			assert_eq!(d.node(s).scroll[1], 0.0, "the provisional offset reaches the top");
		}
		for &row in &rows[..hidden] {
			d.set_style(row, "");
		}
		d.set_style(rows[4], gap);
		d.end_layout_batch();
		assert_eq!(d.node(s).scroll[1], 200.0, "{hidden} hidden rows, gap {gap:?}");
	}
}

#[test]
fn a_hidden_row_moves_with_its_wrapper_without_losing_its_place() {
	let (mut d, s, rows) = list();
	let wrapper = d.create(Tag::Div);
	d.append(s, wrapper);
	for &row in &rows {
		d.append(wrapper, row);
	}
	d.scroll_to(s, 0.0, 200.0, ScrollBehavior::Instant);
	d.flush();
	d.set_scroll_anchor(wrapper, Some(200.0));

	d.begin_layout_batch();
	for &row in &rows[..6] {
		d.set_style(row, "display:none");
	}
	grow_above(&mut d, s, &[wrapper]);
	d.flush();
	assert_eq!(d.node(s).scroll[1], 400.0, "the wrapper moved down");
	for &row in &rows[..6] {
		d.set_style(row, "");
	}
	d.end_layout_batch();
	assert_eq!(shown_at(&d, s, rows[5]), 0.0);
	assert_eq!(d.scroll_anchor(wrapper), Some(200.0));
}

#[test]
fn a_removed_row_gives_way_before_more_content_arrives_above() {
	let (mut d, s, rows) = list();
	d.scroll_to(s, 0.0, 200.0, ScrollBehavior::Instant);
	d.flush();
	d.begin_layout_batch();
	d.remove(rows[5]);
	d.flush();
	grow_above(&mut d, s, &rows);
	d.end_layout_batch();
	assert_eq!(shown_at(&d, s, rows[6]), 0.0);
}

#[test]
fn a_layout_batch_clamps_only_to_the_committed_scroll_range() {
	let (mut d, s, rows) = list();
	d.scroll_to(s, 0.0, 1600.0, ScrollBehavior::Instant);
	d.flush();
	d.begin_layout_batch();
	for &row in &rows[45..] {
		d.set_style(row, "display:none");
	}
	d.flush();
	for &row in &rows[45..] {
		d.set_style(row, "");
	}
	d.end_layout_batch();
	assert_eq!(d.node(s).scroll[1], 1600.0, "temporary shrink must not lose the reading position");

	d.begin_layout_batch();
	for &row in &rows[45..] {
		d.set_style(row, "display:none");
	}
	d.end_layout_batch();
	assert_eq!(d.node(s).scroll[1], 1500.0, "committed shrink still clamps to the new end");
}

#[test]
fn a_reveal_in_a_layout_batch_clamps_to_the_range_its_commit_publishes() {
	// A host mounts the last rows of a virtual list, estimated at 40px but
	// 100px tall, and reveals one of them inside its layout batch, while the
	// range is still the estimates': the reveal ends at the list's end, not
	// short of it by what the rows outgrew.
	let mut d = Document::new();
	let errors =
		d.add_sheet("t.css", "html,body{margin:0}.s{overflow:auto;height:300px}.r{height:100px}");
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let s = d.create(Tag::Div);
	d.add_class(s, "s");
	d.append(body, s);
	d.sync_items(s, crate::ItemSelection::Mount, (0..50).map(|i| (i, 0)), |_, _| 40.0);
	d.flush();
	d.begin_layout_batch();
	let rows: Vec<NodeId> = (0..3)
		.map(|_| {
			let r = d.create(Tag::Div);
			d.add_class(r, "r");
			d.append(s, r);
			r
		})
		.collect();
	d.set_mounted_items(s, 47, &rows);
	d.scroll_into_view(rows[1], ScrollBlock::Start);
	d.end_layout_batch();
	let max = d.max_scroll(s)[1];
	// 47 estimated rows and three measured ones, less the 300px scrollport.
	assert_eq!(max, 47.0 * 40.0, "the commit publishes the rows' height");
	assert_eq!(d.node(s).scroll[1], max, "the reveal reaches the end");
}

#[test]
fn a_reveal_in_a_layout_batch_reaches_a_row_the_committed_range_had_no_room_for() {
	// A page shorter than the scrollport replaced by a long one inside a
	// host's layout batch, which reveals a row far down the new page while
	// the range is still the short page's: the reveal clamps to the top,
	// yet the commit lands the row there.
	let mut d = Document::new();
	let errors =
		d.add_sheet("t.css", "html,body{margin:0}.s{overflow:auto;height:300px}.r{height:40px}");
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let s = d.create(Tag::Div);
	d.add_class(s, "s");
	d.append(body, s);
	let page = d.create(Tag::Div);
	d.append(s, page);
	let short = d.create(Tag::Div);
	d.add_class(short, "r");
	d.append(page, short);
	d.sync_items(s, crate::ItemSelection::Mount, [(1, 0)], |_, _| 40.0);
	d.set_mounted_items(s, 0, &[page]);
	d.flush();
	assert_eq!(d.max_scroll(s)[1], 0.0, "the short page fits");

	d.begin_layout_batch();
	d.remove(short);
	let rows: Vec<NodeId> = (0..50)
		.map(|_| {
			let r = d.create(Tag::Div);
			d.add_class(r, "r");
			d.append(page, r);
			r
		})
		.collect();
	d.scroll_into_view(rows[40], ScrollBlock::Start);
	assert_eq!(d.node(s).scroll[1], 0.0, "the provisional range leaves no room");
	d.end_layout_batch();
	assert_eq!(d.node(s).scroll[1], 1600.0, "the commit reaches the row");
	assert_eq!(shown_at(&d, s, rows[40]), 0.0, "the row sits at the top");
}

#[test]
fn a_container_at_its_top_does_not_anchor() {
	let (mut d, s, rows) = list();
	grow_above(&mut d, s, &rows);
	d.flush();
	assert_eq!(d.node(s).scroll[1], 0.0);
	assert_eq!(shown_at(&d, s, rows[0]), 200.0, "content grows below the top");
}

#[test]
fn a_held_line_stays_on_what_lay_on_it() {
	let mut d = Document::new();
	let errors = d.add_sheet("t.css", "html,body{margin:0}.r{height:40px}.big{height:200px}");
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let root = d.create(Tag::Div);
	d.append(body, root);
	let rows: Vec<NodeId> = (0..50)
		.map(|_| {
			let r = d.create(Tag::Div);
			d.add_class(r, "r");
			d.append(root, r);
			r
		})
		.collect();
	d.flush();
	d.set_scroll_anchor(root, Some(1010.0));
	grow_above(&mut d, root, &rows);
	d.flush();
	assert_eq!(d.scroll_anchor(root), Some(1210.0), "10px into row 25, as before");
	d.set_scroll_anchor(root, None);
	assert_eq!(d.scroll_anchor(root), None);
}

#[test]
fn a_held_line_on_a_tail_preview_stays_when_the_preview_shows_its_head() {
	// A clip showing the last 100px of its content, pulled up above it.
	let mut d = Document::new();
	let errors = d.add_sheet(
		"t.css",
		"html,body{margin:0}.r{height:40px}.clip{overflow:hidden;height:100px}.lines{height:1000px;\
		 margin-top:-900px}.lines.head{margin-top:0}",
	);
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let root = d.create(Tag::Div);
	d.append(body, root);
	for _ in 0..10 {
		let r = d.create(Tag::Div);
		d.add_class(r, "r");
		d.append(root, r);
	}
	let clip = d.create(Tag::Div);
	d.add_class(clip, "clip");
	d.append(root, clip);
	let lines = d.create(Tag::Div);
	d.add_class(lines, "lines");
	d.append(clip, lines);
	d.flush();
	d.set_scroll_anchor(root, Some(450.0));
	d.add_class(lines, "head");
	d.flush();
	assert_eq!(d.scroll_anchor(root), Some(450.0), "the preview did not move");
}

#[test]
fn a_line_held_after_a_box_moved_is_not_held_by_where_it_was() {
	let mut d = Document::new();
	let errors = d.add_sheet("t.css", "html,body{margin:0}.r{height:40px}");
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let root = d.create(Tag::Div);
	d.append(body, root);
	let rows: Vec<NodeId> = (0..50)
		.map(|_| {
			let r = d.create(Tag::Div);
			d.add_class(r, "r");
			d.append(root, r);
			r
		})
		.collect();
	d.flush();
	// The last row moves before row 25; before the next layout, a line is
	// held 10 px into row 25: on it, not on the row moved there, whose last
	// layout put it far below.
	d.insert_before(root, rows[49], Some(rows[25]));
	d.set_scroll_anchor(root, Some(1010.0));
	d.flush();
	assert_eq!(d.scroll_anchor(root), Some(1050.0), "10 px into row 25, pushed down a row");
}

#[test]
fn a_held_line_on_a_list_outlives_its_item_but_not_the_list() {
	let mut d = Document::new();
	let errors = d.add_sheet("t.css", "html,body{margin:0}.r{height:40px}");
	assert!(errors.is_empty(), "{errors:?}");
	let body = d.body();
	let root = d.create(Tag::Div);
	d.append(body, root);
	let list = d.create(Tag::Div);
	d.append(root, list);
	let mut mounted: Vec<NodeId> = Vec::new();
	let mut mount = |d: &mut Document, keys: &[u64]| {
		d.sync_items(list, crate::ItemSelection::Mount, keys.iter().map(|&k| (k, 0)), |_, _| 40.0);
		for &row in &mounted {
			d.remove(row);
		}
		mounted = keys
			.iter()
			.map(|_| {
				let r = d.create(Tag::Div);
				d.add_class(r, "r");
				d.append(list, r);
				r
			})
			.collect();
		d.set_mounted_items(list, 0, &mounted);
		d.flush();
	};
	let keys: Vec<u64> = (0..30).collect();
	mount(&mut d, &keys);
	// 30px above row 11's top: on row 10.
	d.set_scroll_anchor(root, Some(410.0));
	d.flush();
	let without: Vec<u64> = keys.iter().copied().filter(|&k| k != 10).collect();
	mount(&mut d, &without);
	assert_eq!(d.scroll_anchor(root), Some(370.0), "row 10 gone, 30px above row 11 still");
	let other: Vec<u64> = (100..130).collect();
	mount(&mut d, &other);
	assert_eq!(d.scroll_anchor(root), None, "another list shown in its place: let go");
}

#[test]
fn item_decorations_do_not_move_a_held_line_when_the_window_unmounts() {
	let mut d = Document::new();
	let errors = d.add_sheet("t.css", "html,body{margin:0}.head{height:30px}.row{height:40px}");
	assert!(errors.is_empty(), "{errors:?}");
	let root = d.create(Tag::Div);
	d.append(d.body(), root);
	let list = d.create(Tag::Div);
	d.append(root, list);
	d.sync_items(list, crate::ItemSelection::Mount, (0..30).map(|key| (key, 0)), |_, _| 70.0);
	let mut rows = Vec::new();
	for _ in 0..30 {
		let head = d.create(Tag::Div);
		d.add_class(head, "head");
		d.append(list, head);
		let row = d.create(Tag::Div);
		d.add_class(row, "row");
		d.append(list, row);
		rows.push(row);
	}
	d.set_mounted_items(list, 0, &rows);
	d.flush();
	d.set_scroll_anchor(root, Some(740.0));
	for &row in &rows {
		d.remove(row);
	}
	d.set_mounted_items(list, 0, &[]);
	d.flush();
	assert_eq!(
		d.scroll_anchor(root),
		Some(740.0),
		"the item's slot includes its preceding decoration"
	);
}

#[test]
fn a_smooth_scroll_lands_on_the_content_it_was_heading_for() {
	let (mut d, s, rows) = list();
	d.update(1000.0);
	d.scroll_to(s, 0.0, 400.0, ScrollBehavior::Smooth);
	d.update(1016.0);
	d.update(1032.0);
	assert!(d.node(s).scroll[1] > 0.0);
	grow_above(&mut d, s, &rows);
	let mut t = 1048.0;
	while d.update(t) {
		t += 16.0;
	}
	assert_eq!(d.node(s).scroll[1], 600.0);
	assert_eq!(shown_at(&d, s, rows[10]), 0.0);
}

/// Scrolling on through the same layout resumes the choice where the last
/// one stopped; scrolling back up chooses from the first row again.
#[test]
fn scrolling_down_then_up_anchors_the_row_that_shows_first() {
	let (mut d, s, rows) = list();
	for top in [1000.0, 1400.0] {
		d.scroll_to(s, 0.0, top, ScrollBehavior::Instant);
		d.flush();
	}
	d.add_class(rows[30], "big");
	d.flush();
	assert_eq!(d.node(s).scroll[1], 1560.0, "row 35 stays at the top");
	assert_eq!(shown_at(&d, s, rows[35]), 0.0);

	for top in [1800.0, 600.0] {
		d.scroll_to(s, 0.0, top, ScrollBehavior::Instant);
		d.flush();
	}
	d.add_class(rows[20], "big");
	d.flush();
	assert_eq!(d.node(s).scroll[1], 600.0, "row 15, above the growing row, holds");
	assert_eq!(shown_at(&d, s, rows[15]), 0.0);
}
