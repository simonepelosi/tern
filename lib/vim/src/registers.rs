//! Vim registers: unnamed (`""`), yank (`"0`), numbered (`"1`–`"9`),
//! named (`"a`–`"z`, uppercase appends), system clipboard (`"+` / `"*`),
//! and black hole (`"_`).

use std::sync::Arc;

use stencil_hash::HashMap;

/// Shape of text stored in a register.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RegisterKind {
	/// Plain characterwise text.
	#[default]
	Charwise,
	/// Whole line(s); pastes on a new line below/above.
	Linewise,
	/// Rectangular block of lines (`\n`-separated rows).
	Blockwise,
}

/// Stored register content.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegisterEntry {
	/// Register payload.
	pub text: String,
	/// Selection shape when captured.
	pub kind: RegisterKind,
}

impl RegisterEntry {
	/// Creates a new register entry.
	#[must_use]
	pub fn new(text: impl Into<String>, kind: RegisterKind) -> Self {
		Self { text: text.into(), kind }
	}
}

/// Bank of Vim registers.
#[derive(Clone, Debug, Default)]
pub struct RegisterBank {
	/// Share ordinary yanks, deletes, changes and puts with the clipboard.
	pub(super) share_clipboard: bool,
	/// Last entry sent to the clipboard. Keep its shape even when a named
	/// write displaces the unnamed register, without copying its text again.
	clipboard: Option<Arc<RegisterEntry>>,
	/// Unnamed register (`""`).
	unnamed: Option<Arc<RegisterEntry>>,
	/// Latest yank (`"0`).
	yank: Option<Arc<RegisterEntry>>,
	/// Small/delete ring (`"1`–`"9`).
	numbered: [Option<Arc<RegisterEntry>>; 9],
	/// Named registers (`"a`–`"z`).
	named: HashMap<char, Arc<RegisterEntry>>,
}

impl RegisterBank {
	/// Whether `c` is a valid register name after `"`.
	#[must_use]
	pub const fn is_valid_name(c: char) -> bool {
		matches!(c, '"' | '0'..='9' | 'a'..='z' | 'A'..='Z' | '+' | '*' | '_')
	}

	pub(super) const fn uses_clipboard(&self, reg: Option<char>) -> bool {
		matches!(reg, Some('+' | '*')) || (reg.is_none() && self.share_clipboard)
	}

	/// Stores `entry` in `reg` (or the unnamed register when `None`).
	///
	/// - `"_` (black hole) discards the write completely.
	/// - Uppercase `'A'..='Z'` appends to the corresponding lowercase register.
	/// - `"+` / `"*` and shared unnamed writes also go to `clipboard_out`.
	/// - Yanks populate `"0`; linewise/multiline deletes shift `"1`–`"9`.
	pub fn write(
		&mut self,
		reg: Option<char>,
		entry: RegisterEntry,
		is_yank: bool,
		clipboard_out: &mut Option<String>,
	) {
		if reg == Some('_') {
			return;
		}
		if let Some(c @ 'A'..='Z') = reg
			&& let Some(named) = self.named.get_mut(&c.to_ascii_lowercase())
		{
			self.unnamed = None;
			let existing = Arc::make_mut(named);
			if existing.kind == RegisterKind::Linewise
				&& !existing.text.ends_with('\n')
				&& !entry.text.is_empty()
			{
				existing.text.push('\n');
			}
			existing.text.push_str(&entry.text);
			if entry.kind == RegisterKind::Linewise {
				existing.kind = RegisterKind::Linewise;
			}
			self.unnamed = Some(Arc::clone(named));
			return;
		}
		let entry = Arc::new(entry);
		if self.uses_clipboard(reg) {
			*clipboard_out = Some(entry.text.clone());
			self.clipboard = Some(Arc::clone(&entry));
		}
		match reg {
			None | Some('"' | '+' | '*') => {
				if is_yank {
					self.yank = Some(Arc::clone(&entry));
				} else if matches!(reg, None | Some('"'))
					&& (entry.kind == RegisterKind::Linewise || entry.text.contains('\n'))
				{
					self.push_numbered(Arc::clone(&entry));
				}
			},
			Some(c @ ('a'..='z' | 'A'..='Z')) => {
				self
					.named
					.insert(c.to_ascii_lowercase(), Arc::clone(&entry));
			},
			Some('0') => self.yank = Some(Arc::clone(&entry)),
			Some(c @ '1'..='9') => {
				self.numbered[(c as usize) - ('1' as usize)] = Some(Arc::clone(&entry));
			},
			Some(_) => return,
		}
		self.unnamed = Some(entry);
	}

	/// Reads register `reg` (or unnamed when `None`).
	///
	/// Clipboard puts prefer the host's current text. Without a clipboard
	/// reader they still work from the unnamed register.
	#[must_use]
	pub fn read(&self, reg: Option<char>, clipboard: Option<&str>) -> Option<RegisterEntry> {
		if self.uses_clipboard(reg)
			&& let Some(text) = clipboard
		{
			if let Some(entry) = self.clipboard.as_deref()
				&& (entry.text == text
					// Windows clipboard reads normalize CRLF to LF.
					|| (entry.text.contains("\r\n")
						&& entry.text.ends_with('\n') == text.ends_with('\n')
						&& entry.text.lines().eq(text.lines())))
			{
				return Some(entry.clone());
			}
			return Some(RegisterEntry::new(text, RegisterKind::Charwise));
		}
		match reg {
			None | Some('"' | '+' | '*') => self.unnamed.as_deref(),
			Some('0') => self.yank.as_deref(),
			Some(c @ '1'..='9') => self.numbered[(c as usize) - ('1' as usize)].as_deref(),
			Some(c @ ('a'..='z' | 'A'..='Z')) => {
				self.named.get(&c.to_ascii_lowercase()).map(Arc::as_ref)
			},
			Some(_) => None,
		}
		.cloned()
	}

	/// Shifts `"1`–`"9` down by one and puts `entry` in `"1`.
	fn push_numbered(&mut self, entry: Arc<RegisterEntry>) {
		for i in (1..self.numbered.len()).rev() {
			self.numbered[i] = self.numbered[i - 1].take();
		}
		self.numbered[0] = Some(entry);
	}
}
