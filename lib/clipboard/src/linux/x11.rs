//! ICCCM selection transfers on an unmapped input-only window.

use std::{cell::OnceCell, io, os::fd::AsRawFd, sync::Arc, time::Instant};

use stencil_filetype::clipboard::LINUX_TEXT;
use x11rb::{
	CURRENT_TIME, NONE,
	connection::{Connection as _, RequestConnection as _},
	protocol::{
		Event,
		xproto::{
			Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
			PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent,
			Timestamp, Window, WindowClass,
		},
	},
	rust_connection::RustConnection,
	wrapper::ConnectionExt as _,
};

use super::{MAX_BYTES, Read, Reply, Request, TIMEOUT, timeout, too_large, wait};

x11rb::atom_manager! {
	Atoms: AtomsCookie {
		CLIPBOARD, TARGETS, TIMESTAMP, INCR, UTF8_STRING, TEXT, STENCIL_SELECTION,
	}
}

struct Display {
	conn:   RustConnection,
	window: Window,
	atoms:  Atoms,
}

pub(super) fn request(request: Request, deadline: Instant) -> io::Result<Reply> {
	let (conn, screen) = RustConnection::connect(None).map_err(io::Error::other)?;
	let root = conn
		.setup()
		.roots
		.get(screen)
		.ok_or_else(|| io::Error::other("no X11 screen"))?
		.root;
	let window = conn.generate_id().map_err(io::Error::other)?;
	let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
	conn
		.create_window(0, window, root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux)
		.map_err(io::Error::other)?;
	let atoms = Atoms::new(&conn)
		.map_err(io::Error::other)?
		.reply()
		.map_err(io::Error::other)?;
	let display = Display { conn, window, atoms };
	match request {
		Request::Read(kind) => display.read(kind, deadline).map(Reply::Data),
		Request::Copy(text) => display.claim(text, deadline),
	}
}

impl Display {
	fn event(&self, deadline: Instant) -> io::Result<Event> {
		self.conn.flush().map_err(io::Error::other)?;
		while Instant::now() < deadline {
			if let Some(event) = self.conn.poll_for_event().map_err(io::Error::other)? {
				return Ok(event);
			}
			wait(self.conn.stream().as_raw_fd(), libc::POLLIN, deadline)?;
		}
		Err(timeout())
	}

	fn owner(&self) -> io::Result<Window> {
		Ok(self
			.conn
			.get_selection_owner(self.atoms.CLIPBOARD)
			.map_err(io::Error::other)?
			.reply()
			.map_err(io::Error::other)?
			.owner)
	}

	fn read(&self, kind: Read, deadline: Instant) -> io::Result<Option<Vec<u8>>> {
		let owner = self.owner()?;
		if owner == NONE {
			return Ok(None);
		}
		let Some((_, targets)) = self.convert(self.atoms.TARGETS, deadline, 4096 * 4)? else {
			// Some small selection owners don't implement TARGETS.
			return match kind {
				Read::Text => self
					.convert(self.atoms.UTF8_STRING, deadline, MAX_BYTES)
					.map(|data| data.map(|(_, bytes)| bytes)),
				Read::Picture => Ok(None),
			};
		};
		let mut cookies = Vec::with_capacity(targets.len() / 4);
		for &word in targets.as_chunks::<4>().0 {
			let atom = u32::from_ne_bytes(word);
			if atom != NONE {
				cookies.push((atom, self.conn.get_atom_name(atom).map_err(io::Error::other)?));
			}
		}
		let mut names = Vec::with_capacity(cookies.len());
		for (atom, cookie) in cookies {
			if let Ok(reply) = cookie.reply()
				&& let Ok(name) = String::from_utf8(reply.name)
			{
				names.push((atom, name));
			}
		}
		let Some(mime) = kind.target(names.iter().map(|(_, name)| name.as_str())) else {
			return Ok(None);
		};
		let Some(&(target, _)) = names.iter().find(|(_, name)| name == mime) else {
			return Ok(None);
		};
		if self.owner()? != owner {
			return Ok(None);
		}
		let Some((ty, bytes)) = self.convert(target, deadline, MAX_BYTES)? else {
			return Err(io::Error::other("X11 clipboard owner refused conversion"));
		};
		if matches!(kind, Read::Text) && ty == u32::from(AtomEnum::STRING) && !bytes.is_ascii() {
			let len = bytes.len() + bytes.iter().filter(|b| !b.is_ascii()).count();
			if len > MAX_BYTES {
				return Err(too_large());
			}
			let mut text = String::with_capacity(len);
			text.extend(bytes.into_iter().map(char::from));
			return Ok(Some(text.into_bytes()));
		}
		Ok(Some(bytes))
	}

	fn convert(
		&self,
		target: Atom,
		deadline: Instant,
		max: usize,
	) -> io::Result<Option<(Atom, Vec<u8>)>> {
		let property = self.atoms.STENCIL_SELECTION;
		self
			.conn
			.convert_selection(self.window, self.atoms.CLIPBOARD, target, property, CURRENT_TIME)
			.map_err(io::Error::other)?;
		loop {
			if let Event::SelectionNotify(e) = self.event(deadline)?
				&& e.requestor == self.window
				&& e.selection == self.atoms.CLIPBOARD
				&& e.target == target
			{
				if e.property != property {
					return Ok(None);
				}
				break;
			}
		}
		let mut bytes = Vec::new();
		let mut incremental = false;
		loop {
			let start = bytes.len();
			// Reading and deleting the last part releases the next INCR chunk.
			let ty = loop {
				if Instant::now() >= deadline {
					return Err(timeout());
				}
				let offset = (bytes.len() - start) / 4;
				let reply = self
					.conn
					.get_property(true, self.window, property, AtomEnum::ANY, offset as u32, 1 << 18)
					.map_err(io::Error::other)?
					.reply()
					.map_err(io::Error::other)?;
				if reply.type_ == NONE || (reply.bytes_after != 0 && reply.value.is_empty()) {
					return Err(io::Error::other("invalid X11 clipboard property"));
				}
				if reply.value.len() > max - bytes.len()
					|| reply.bytes_after as usize > max - bytes.len() - reply.value.len()
				{
					return Err(too_large());
				}
				if bytes.capacity() == 0 {
					bytes = reply.value;
				} else {
					bytes.extend_from_slice(&reply.value);
				}
				if reply.bytes_after == 0 {
					break reply.type_;
				}
			};
			if !incremental && ty == self.atoms.INCR {
				bytes.clear(); // The first property is a size hint, not data.
				incremental = true;
			} else if !incremental || bytes.len() == start {
				return Ok(Some((ty, bytes)));
			}
			loop {
				if let Event::PropertyNotify(e) = self.event(deadline)?
					&& e.window == self.window
					&& e.atom == property
					&& e.state == Property::NEW_VALUE
				{
					break;
				}
			}
		}
	}

	fn claim(self, text: Arc<str>, deadline: Instant) -> io::Result<Reply> {
		let mut targets = vec![self.atoms.TARGETS, self.atoms.TIMESTAMP];
		for name in LINUX_TEXT {
			targets.push(
				self
					.conn
					.intern_atom(false, name.as_bytes())
					.map_err(io::Error::other)?
					.reply()
					.map_err(io::Error::other)?
					.atom,
			);
		}
		// A property notification supplies a server timestamp for TIMESTAMP
		// and prevents a delayed claim from replacing a newer selection.
		self
			.conn
			.change_property8(
				PropMode::REPLACE,
				self.window,
				self.atoms.STENCIL_SELECTION,
				AtomEnum::STRING,
				&[],
			)
			.map_err(io::Error::other)?;
		let since = loop {
			if let Event::PropertyNotify(e) = self.event(deadline)? {
				break e.time;
			}
		};
		self
			.conn
			.set_selection_owner(self.window, self.atoms.CLIPBOARD, since)
			.map_err(io::Error::other)?;
		if self.owner()? != self.window {
			return Err(io::Error::other("could not own X11 clipboard"));
		}
		let limit = (256 << 10)
			.min(self.conn.maximum_request_bytes().saturating_sub(32))
			.max(1);
		let owner = Owner {
			display: self,
			since,
			targets,
			text,
			latin1: OnceCell::new(),
			transfers: Vec::new(),
			limit,
		};
		Ok(Reply::Owner(Box::new(move || owner.serve())))
	}
}

struct Transfer {
	window:   Window,
	property: Atom,
	kind:     Atom,
	offset:   usize,
	deadline: Instant,
}

struct Owner {
	display:   Display,
	since:     Timestamp,
	targets:   Vec<Atom>,
	text:      Arc<str>,
	latin1:    OnceCell<Vec<u8>>,
	transfers: Vec<Transfer>,
	limit:     usize,
}

impl Owner {
	fn bytes(&self, kind: Atom) -> &[u8] {
		if kind == u32::from(AtomEnum::STRING) && !self.text.is_ascii() {
			self.latin1.get_or_init(|| {
				self
					.text
					.chars()
					.map(|ch| u8::try_from(ch as u32).unwrap_or(b'?'))
					.collect()
			})
		} else {
			self.text.as_bytes()
		}
	}

	fn serve(mut self) -> io::Result<()> {
		let mut owned = true;
		while owned || !self.transfers.is_empty() {
			let conn = &self.display.conn;
			conn.flush().map_err(io::Error::other)?;
			let event = if let Some(deadline) = self.transfers.iter().map(|t| t.deadline).min() {
				match self.display.event(deadline) {
					Err(err) if err.kind() == io::ErrorKind::TimedOut => {
						while let Some(idx) = self
							.transfers
							.iter()
							.position(|t| t.deadline <= Instant::now())
						{
							self.finish(idx)?;
						}
						continue;
					},
					result => result?,
				}
			} else {
				conn.wait_for_event().map_err(io::Error::other)?
			};
			match event {
				Event::SelectionClear(_) => owned = false,
				Event::SelectionRequest(e) if owned => self.answer(e)?,
				Event::DestroyNotify(e) => self.transfers.retain(|t| t.window != e.window),
				Event::PropertyNotify(e) if e.state == Property::DELETE => {
					if let Some(idx) = self
						.transfers
						.iter()
						.position(|t| t.window == e.window && t.property == e.atom)
					{
						let transfer = &self.transfers[idx];
						let remaining = &self.bytes(transfer.kind)[transfer.offset..];
						let count = remaining.len().min(self.limit);
						conn
							.change_property8(
								PropMode::REPLACE,
								e.window,
								e.atom,
								transfer.kind,
								&remaining[..count],
							)
							.map_err(io::Error::other)?;
						if count == 0 {
							self.finish(idx)?;
						} else {
							self.transfers[idx].offset += count;
							self.transfers[idx].deadline = Instant::now() + TIMEOUT;
						}
					}
				},
				_ => {},
			}
		}
		self.display.conn.flush().map_err(io::Error::other)
	}

	fn finish(&mut self, idx: usize) -> io::Result<()> {
		let window = self.transfers.swap_remove(idx).window;
		if !self.transfers.iter().any(|t| t.window == window) {
			let quiet = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
			self
				.display
				.conn
				.change_window_attributes(window, &quiet)
				.map_err(io::Error::other)?;
		}
		Ok(())
	}

	fn answer(&mut self, e: SelectionRequestEvent) -> io::Result<()> {
		let Display { conn, atoms, .. } = &self.display;
		let window = e.requestor;
		let mut property = if e.property == NONE {
			e.target
		} else {
			e.property
		};
		if e.selection != atoms.CLIPBOARD
			|| !self.targets.contains(&e.target)
			|| (e.time != CURRENT_TIME && (e.time.wrapping_sub(self.since) as i32) < 0)
		{
			property = NONE;
		} else if e.target == atoms.TARGETS {
			conn
				.change_property32(PropMode::REPLACE, window, property, AtomEnum::ATOM, &self.targets)
				.map_err(io::Error::other)?;
		} else if e.target == atoms.TIMESTAMP {
			conn
				.change_property32(
					PropMode::REPLACE,
					window,
					property,
					AtomEnum::INTEGER,
					&[self.since],
				)
				.map_err(io::Error::other)?;
		} else {
			let kind = if e.target == atoms.TEXT {
				atoms.UTF8_STRING
			} else {
				e.target
			};
			let bytes = self.bytes(kind);
			if bytes.len() <= self.limit {
				conn
					.change_property8(PropMode::REPLACE, window, property, kind, bytes)
					.map_err(io::Error::other)?;
			} else {
				let watch = ChangeWindowAttributesAux::new()
					.event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY);
				conn
					.change_window_attributes(window, &watch)
					.map_err(io::Error::other)?;
				conn
					.change_property32(PropMode::REPLACE, window, property, atoms.INCR, &[
						bytes.len() as u32
					])
					.map_err(io::Error::other)?;
				self
					.transfers
					.retain(|t| t.window != window || t.property != property);
				self.transfers.push(Transfer {
					window,
					property,
					kind,
					offset: 0,
					deadline: Instant::now() + TIMEOUT,
				});
			}
		}
		let notify = SelectionNotifyEvent {
			response_type: SELECTION_NOTIFY_EVENT,
			sequence: 0,
			time: e.time,
			requestor: window,
			selection: e.selection,
			target: e.target,
			property,
		};
		conn
			.send_event(false, window, EventMask::NO_EVENT, notify)
			.map_err(io::Error::other)?;
		Ok(())
	}
}
