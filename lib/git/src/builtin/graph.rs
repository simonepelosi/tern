//! The lines `git log --graph` draws beside the commits, as git draws them.

use super::{format::RESET, git::Id, rev::Shown};

/// The colors lines of history take turns in.
const COLORS: [&str; 12] = [
	"\x1b[31m",
	"\x1b[32m",
	"\x1b[33m",
	"\x1b[34m",
	"\x1b[35m",
	"\x1b[36m",
	"\x1b[1;31m",
	"\x1b[1;32m",
	"\x1b[1;33m",
	"\x1b[1;34m",
	"\x1b[1;35m",
	"\x1b[1;36m",
];

/// What the next line of a commit shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
	/// Nothing left: only the lines going on.
	Padding,
	/// A commit came before the last one was done.
	Skip,
	/// Room is made for a merge of many.
	PreCommit,
	Commit,
	/// The edges to a merge's parents.
	PostMerge,
	/// Lines move left to their places.
	Collapsing,
}

/// A line of history: the commit it leads to.
#[derive(Clone, Copy)]
struct Column {
	commit: Id,
	color:  usize,
}

/// A line being drawn.
#[derive(Default)]
struct Line {
	text:  String,
	width: usize,
}

/// The graph as drawn so far.
pub struct Graph {
	color:             bool,
	commit:            Option<Id>,
	parents:           Vec<Id>,
	mark:              char,
	state:             State,
	prev_state:        State,
	width:             usize,
	expansion_row:     usize,
	commit_index:      usize,
	prev_commit_index: usize,
	/// 0: the first parent is to the left; 1: below; `None`: not known yet.
	merge_layout:      Option<usize>,
	edges_added:       i32,
	prev_edges_added:  i32,
	columns:           Vec<Column>,
	new_columns:       Vec<Column>,
	/// The column each screen position leads to.
	mapping:           Vec<Option<usize>>,
	old_mapping:       Vec<Option<usize>>,
	next_color:        usize,
}

impl Graph {
	/// An empty graph.
	pub const fn new(color: bool) -> Self {
		Self {
			color,
			commit: None,
			parents: Vec::new(),
			mark: '*',
			state: State::Padding,
			prev_state: State::Padding,
			width: 0,
			expansion_row: 0,
			commit_index: 0,
			prev_commit_index: 0,
			merge_layout: Some(0),
			edges_added: 0,
			prev_edges_added: 0,
			columns: Vec::new(),
			new_columns: Vec::new(),
			mapping: Vec::new(),
			old_mapping: Vec::new(),
			next_color: COLORS.len() - 1,
		}
	}

	/// Draws `shown` beside its `text` (whose lines end in newlines) and
	/// `more` below it; `apart`: a blank line sets it off from the last one.
	pub fn commit(
		&mut self,
		shown: &Shown,
		text: &[u8],
		more: &[u8],
		apart: bool,
		mark: char,
	) -> Vec<u8> {
		self.update(shown.commit.id, shown.parents.clone(), mark);
		let mut out = Vec::new();
		if apart {
			out.extend_from_slice(self.padding_line().as_bytes());
			out.push(b'\n');
		}
		if self.state == State::Padding {
			out.extend_from_slice(self.padding_line().as_bytes());
		} else {
			loop {
				let (line, commit) = self.next_line();
				out.extend_from_slice(line.as_bytes());
				if commit || self.state == State::Padding {
					break;
				}
				out.push(b'\n');
			}
		}
		let mut first = true;
		for line in text.split_inclusive(|&b| b == b'\n') {
			if !first {
				out.extend_from_slice(self.next_line().0.as_bytes());
			}
			first = false;
			out.extend_from_slice(line);
		}
		while self.state != State::Padding {
			out.extend_from_slice(self.next_line().0.as_bytes());
			out.push(b'\n');
		}
		for line in more.split_inclusive(|&b| b == b'\n') {
			out.extend_from_slice(self.padding_line().as_bytes());
			out.extend_from_slice(line);
		}
		out
	}

	fn set(&mut self, state: State) {
		self.prev_state = self.state;
		self.state = state;
	}

	/// Goes on to commit `id`.
	fn update(&mut self, id: Id, parents: Vec<Id>, mark: char) {
		self.commit = Some(id);
		self.parents = parents;
		self.mark = mark;
		self.prev_commit_index = self.commit_index;
		self.update_columns();
		self.expansion_row = 0;
		self.state = if self.state != State::Padding {
			State::Skip
		} else if self.needs_room() {
			State::PreCommit
		} else {
			State::Commit
		};
	}

	/// How many parents of a merge of many hang off its dashes.
	fn dashed(&self) -> usize {
		(self.parents.len() + self.merge_layout.unwrap_or(0)).saturating_sub(3)
	}

	fn needs_room(&self) -> bool {
		self.parents.len() >= 3
			&& self.commit_index + 1 < self.columns.len()
			&& self.expansion_row < self.dashed() * 2
	}

	fn find_new(&self, id: Id) -> Option<usize> {
		self
			.new_columns
			.iter()
			.position(|column| column.commit == id)
	}

	/// Leads a line to `id`; `at`: the merge's column, for its parents.
	fn insert(&mut self, id: Id, at: Option<usize>) {
		let to = self.find_new(id).unwrap_or_else(|| {
			let color = self
				.columns
				.iter()
				.find(|column| column.commit == id)
				.map_or(self.next_color, |column| column.color);
			self.new_columns.push(Column { commit: id, color });
			self.new_columns.len() - 1
		});
		let place = if self.parents.len() > 1
			&& let Some(at) = at
			&& self.merge_layout.is_none()
		{
			let layout = usize::from(at <= to);
			let distance = at.saturating_sub(to);
			let shift = if distance > 1 { 2 * distance - 3 } else { 1 };
			self.merge_layout = Some(layout);
			self.edges_added = (self.parents.len() + layout) as i32 - 2;
			let place = if layout == 1 {
				self.width
			} else {
				self.width.saturating_sub(shift)
			};
			self.width += 2 * layout;
			place
		} else if self.edges_added > 0 && self.width >= 2 && self.mapping[self.width - 2] == Some(to)
		{
			self.edges_added = -1;
			self.width - 2
		} else {
			self.width += 2;
			self.width - 2
		};
		self.mapping[place] = Some(to);
	}

	fn update_columns(&mut self) {
		std::mem::swap(&mut self.columns, &mut self.new_columns);
		self.new_columns.clear();
		let most = self.columns.len() + self.parents.len();
		self.mapping.clear();
		self.mapping.resize((2 * most).max(1), None);
		self
			.old_mapping
			.resize(self.mapping.len().max(self.old_mapping.len()), None);
		self.width = 0;
		self.prev_edges_added = self.edges_added;
		self.edges_added = 0;
		let mut seen = false;
		for at in 0..=self.columns.len() {
			let known = at < self.columns.len();
			if !known && seen {
				break;
			}
			let id = self
				.columns
				.get(at)
				.map(|column| column.commit)
				.or(self.commit);
			if id == self.commit {
				seen = true;
				self.commit_index = at;
				self.merge_layout = None;
				for parent in self.parents.clone() {
					if self.parents.len() > 1 || !known {
						self.next_color = (self.next_color + 1) % COLORS.len();
					}
					self.insert(parent, Some(at));
				}
				if self.parents.is_empty() {
					self.width += 2;
				}
			} else if let Some(id) = id {
				self.insert(id, None);
			}
		}
		while self.mapping.len() > 1 && self.mapping.last() == Some(&None) {
			self.mapping.pop();
		}
	}

	/// Whether every line is in its place.
	fn settled(&self) -> bool {
		self
			.mapping
			.iter()
			.enumerate()
			.all(|(at, to)| to.is_none_or(|to| to == at / 2))
	}

	fn draw(&self, line: &mut Line, column: Option<&Column>, c: char) {
		line.width += 1;
		if let Some(column) = column.filter(|_| self.color) {
			line.text.push_str(COLORS[column.color]);
			line.text.push(c);
			line.text.push_str(RESET);
		} else {
			line.text.push(c);
		}
	}

	fn blank(line: &mut Line, count: usize) {
		line.width += count;
		line.text.extend(std::iter::repeat_n(' ', count));
	}

	/// Fills `line` up to the graph's width.
	fn padded(&self, mut line: Line) -> String {
		let short = self.width.saturating_sub(line.width);
		Self::blank(&mut line, short);
		line.text
	}

	/// The next line of the commit, and whether it is the commit's own.
	fn next_line(&mut self) -> (String, bool) {
		let mut line = Line::default();
		let mut commit = false;
		match self.state {
			State::Padding => self.padding(&mut line),
			State::Skip => {
				line.text.push_str("...");
				line.width += 3;
				let next = if self.needs_room() {
					State::PreCommit
				} else {
					State::Commit
				};
				self.set(next);
			},
			State::PreCommit => self.pre_commit(&mut line),
			State::Commit => {
				self.commit_line(&mut line);
				commit = true;
			},
			State::PostMerge => self.post_merge(&mut line),
			State::Collapsing => self.collapsing(&mut line),
		}
		(self.padded(line), commit)
	}

	/// The lines going on, for text beside no commit.
	fn padding_line(&mut self) -> String {
		if self.state != State::Commit {
			return self.next_line().0;
		}
		let mut line = Line::default();
		for column in &self.columns {
			self.draw(&mut line, Some(column), '|');
			let room = if Some(column.commit) == self.commit && self.parents.len() > 2 {
				(self.parents.len() - 2) * 2
			} else {
				1
			};
			Self::blank(&mut line, room);
		}
		self.prev_state = State::Padding;
		self.padded(line)
	}

	fn padding(&self, line: &mut Line) {
		for column in &self.new_columns {
			self.draw(line, Some(column), '|');
			Self::blank(line, 1);
		}
	}

	fn pre_commit(&mut self, line: &mut Line) {
		let mut seen = false;
		for (at, column) in self.columns.iter().enumerate() {
			if Some(column.commit) == self.commit {
				seen = true;
				self.draw(line, Some(column), '|');
				Self::blank(line, self.expansion_row);
			} else {
				let leans = seen
					&& (self.expansion_row > 0
						|| self.prev_state == State::PostMerge && self.prev_commit_index < at);
				self.draw(line, Some(column), if leans { '\\' } else { '|' });
			}
			Self::blank(line, 1);
		}
		self.expansion_row += 1;
		if !self.needs_room() {
			self.set(State::Commit);
		}
	}

	fn commit_line(&mut self, line: &mut Line) {
		let mut seen = false;
		for at in 0..=self.columns.len() {
			let column = self.columns.get(at);
			if column.is_none() && seen {
				break;
			}
			if column.map(|column| column.commit).or(self.commit) == self.commit {
				seen = true;
				line.text.push(self.mark);
				line.width += 1;
				if self.parents.len() > 2 {
					let dashed = self.dashed();
					for n in 0..dashed {
						let to = self
							.mapping
							.get((self.commit_index + n + 2) * 2)
							.copied()
							.flatten()
							.and_then(|to| self.new_columns.get(to));
						self.draw(line, to, '-');
						self.draw(line, to, if n + 1 == dashed { '.' } else { '-' });
					}
				}
			} else {
				let leans = match self.edges_added {
					2.. => seen,
					1 => {
						seen
							&& self.prev_state == State::PostMerge
							&& self.prev_edges_added > 0
							&& self.prev_commit_index < at
					},
					_ => false,
				};
				let c = if leans {
					'\\'
				} else if !(seen && self.edges_added > 0)
					&& self.prev_state == State::Collapsing
					&& self.old_mapping.get(2 * at + 1).copied().flatten() == Some(at)
					&& self
						.mapping
						.get(2 * at)
						.copied()
						.flatten()
						.is_none_or(|to| to < at)
				{
					'/'
				} else {
					'|'
				};
				self.draw(line, column, c);
			}
			Self::blank(line, 1);
		}
		let next = if self.parents.len() > 1 {
			State::PostMerge
		} else if self.settled() {
			State::Padding
		} else {
			State::Collapsing
		};
		self.set(next);
	}

	fn post_merge(&mut self, line: &mut Line) {
		const EDGES: [char; 3] = ['/', '|', '\\'];
		let mut seen = false;
		let mut parent_column: Option<&Column> = None;
		let layout = self.merge_layout.unwrap_or(0);
		for at in 0..=self.columns.len() {
			let column = self.columns.get(at);
			if column.is_none() && seen {
				break;
			}
			let id = column.map(|column| column.commit).or(self.commit);
			if id == self.commit {
				seen = true;
				let mut edge = layout;
				for (n, parent) in self.parents.iter().enumerate() {
					let to = self.find_new(*parent).map(|to| &self.new_columns[to]);
					self.draw(line, to, EDGES[edge]);
					if edge == 2 {
						if self.edges_added > 0 || n + 1 < self.parents.len() {
							Self::blank(line, 1);
						}
					} else {
						edge += 1;
					}
				}
				if self.edges_added == 0 {
					Self::blank(line, 1);
				}
			} else if seen {
				self.draw(line, column, if self.edges_added > 0 { '\\' } else { '|' });
				Self::blank(line, 1);
			} else {
				self.draw(line, column, '|');
				if layout != 0 || at + 1 != self.commit_index {
					if parent_column.is_some() {
						self.draw(line, parent_column, '_');
					} else {
						Self::blank(line, 1);
					}
				}
			}
			if id == self.parents.first().copied() {
				parent_column = column;
			}
		}
		let next = if self.settled() {
			State::Padding
		} else {
			State::Collapsing
		};
		self.set(next);
	}

	fn collapsing(&mut self, line: &mut Line) {
		let size = self.mapping.len();
		std::mem::swap(&mut self.mapping, &mut self.old_mapping);
		self.mapping.clear();
		self.mapping.resize(size, None);
		// The one line that may move more than a step.
		let mut edge: Option<usize> = None;
		let mut edge_to: Option<usize> = None;
		for at in 0..size {
			let Some(to) = self.old_mapping[at] else {
				continue;
			};
			if to * 2 == at {
				self.mapping[at] = Some(to);
			} else if self.mapping[at - 1].is_none() {
				self.mapping[at - 1] = Some(to);
				if edge.is_none() {
					edge = Some(at);
					edge_to = Some(to);
					let mut step = to * 2 + 3;
					while step + 2 < at {
						self.mapping[step] = Some(to);
						step += 2;
					}
				}
			} else if self.mapping[at - 1] != Some(to) {
				// Across the line to the left.
				self.mapping[at - 2] = Some(to);
				edge.get_or_insert(at);
			}
		}
		self.old_mapping.clone_from(&self.mapping);
		if self.mapping.last() == Some(&None) {
			self.mapping.pop();
		}
		let mut flat = false;
		for at in 0..self.mapping.len() {
			let Some(to) = self.mapping[at] else {
				Self::blank(line, 1);
				continue;
			};
			let column = self.new_columns[to];
			if to * 2 == at {
				self.draw(line, Some(&column), '|');
			} else if Some(to) == edge_to && edge.is_none_or(|edge| at + 1 != edge) {
				if at != to * 2 + 3 {
					self.mapping[at] = None;
				}
				flat = true;
				self.draw(line, Some(&column), '_');
			} else {
				if flat && edge.is_some_and(|edge| at < edge) {
					self.mapping[at] = None;
				}
				self.draw(line, Some(&column), '/');
			}
		}
		if self.settled() {
			self.set(State::Padding);
		}
	}
}
