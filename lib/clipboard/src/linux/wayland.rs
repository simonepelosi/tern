//! Data control needs neither a surface nor the input serial required by
//! wl_data_device. Prefer the standard protocol, then its wlroots precursor.

use std::{
	fs::File,
	io::{self, Read as _, Write as _},
	os::fd::{AsFd, AsRawFd, OwnedFd},
	sync::{Arc, LazyLock},
	time::Instant,
};

use parking_lot::Mutex;
use stencil_filetype::clipboard::LINUX_TEXT;
use stencil_thread::{Builder, Qos};
use wayland_client::{
	Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
	globals::{GlobalListContents, registry_queue_init},
	protocol::{
		wl_registry::{self, WlRegistry},
		wl_seat::WlSeat,
	},
};

use super::{MAX_BYTES, Read, Reply, Request, TIMEOUT, timeout, too_large, wait};

pub(super) struct Client {
	connection: Connection,
	queue:      EventQueue<State>,
	device:     Device,
	state:      State,
}

enum Device {
	Ext(ext::Manager, ext::Device),
	Wlr(wlr::Manager, wlr::Device),
}

enum Offer {
	Ext(ext::Offer),
	Wlr(wlr::Offer),
}

impl Drop for Offer {
	fn drop(&mut self) {
		match self {
			Self::Ext(offer) => offer.destroy(),
			Self::Wlr(offer) => offer.destroy(),
		}
	}
}

#[derive(Default)]
struct State {
	selection: Option<Offer>,
	finished:  bool,
}

// WAYLAND_SOCKET is a one-shot inherited connection, unlike WAYLAND_DISPLAY.
fn connection() -> io::Result<Connection> {
	static INHERITED: LazyLock<Option<Result<Connection, String>>> = LazyLock::new(|| {
		std::env::var_os("WAYLAND_SOCKET")
			.map(|_| Connection::connect_to_env().map_err(|err| err.to_string()))
	});
	if let Some(conn) = INHERITED.as_ref() {
		return conn.clone().map_err(io::Error::other);
	}
	Connection::connect_to_env().map_err(io::Error::other)
}

pub(super) fn connect() -> io::Result<Client> {
	let connection = connection()?;
	let (globals, mut queue) =
		registry_queue_init::<State>(&connection).map_err(io::Error::other)?;
	let qh = queue.handle();
	let seat: WlSeat = globals.bind(&qh, 1..=5, ()).map_err(io::Error::other)?;
	let device = if let Ok(manager) = globals.bind::<ext::Manager, _, _>(&qh, 1..=1, ()) {
		let device = manager.get_data_device(&seat, &qh, ());
		Device::Ext(manager, device)
	} else {
		let manager: wlr::Manager = globals.bind(&qh, 1..=1, ()).map_err(io::Error::other)?;
		let device = manager.get_data_device(&seat, &qh, ());
		Device::Wlr(manager, device)
	};
	globals.destroy();
	if seat.version() >= 5 {
		seat.release();
	}
	let mut state = State::default();
	queue.roundtrip(&mut state).map_err(io::Error::other)?;
	if state.finished {
		return Err(io::Error::other("Wayland clipboard unavailable"));
	}
	Ok(Client { connection, queue, device, state })
}

impl Drop for Client {
	fn drop(&mut self) {
		self.state.selection.take();
		match &self.device {
			Device::Ext(manager, device) => {
				device.destroy();
				manager.destroy();
			},
			Device::Wlr(manager, device) => {
				device.destroy();
				manager.destroy();
			},
		}
		let _ = self.connection.flush();
	}
}

impl Client {
	pub(super) fn request(mut self, request: &Request, deadline: Instant) -> io::Result<Reply> {
		if Instant::now() >= deadline {
			return Err(timeout());
		}
		let text = match request {
			Request::Copy(text) => text,
			Request::Read(kind) => {
				let bytes = match &self.state.selection {
					Some(Offer::Ext(offer)) => {
						self.receive(offer, *kind, deadline, |mime, fd| offer.receive(mime, fd))
					},
					Some(Offer::Wlr(offer)) => {
						self.receive(offer, *kind, deadline, |mime, fd| offer.receive(mime, fd))
					},
					None => Ok(None),
				};
				return bytes.map(Reply::Data);
			},
		};
		let qh = self.queue.handle();
		macro_rules! claim {
			($manager:expr, $device:expr) => {{
				let source = $manager.create_data_source(&qh, Arc::clone(text));
				for mime in LINUX_TEXT {
					source.offer(mime.to_owned());
				}
				$device.set_selection(Some(&source));
			}};
		}
		match &self.device {
			Device::Ext(manager, device) => claim!(manager, device),
			Device::Wlr(manager, device) => claim!(manager, device),
		}
		self
			.queue
			.roundtrip(&mut self.state)
			.map_err(io::Error::other)?;
		if self.state.finished {
			return Err(io::Error::other("Wayland clipboard claim cancelled"));
		}
		Ok(Reply::Owner(Box::new(move || {
			while !self.state.finished {
				self
					.queue
					.blocking_dispatch(&mut self.state)
					.map_err(io::Error::other)?;
			}
			Ok(())
		})))
	}

	fn receive(
		&self,
		offer: &impl Proxy,
		kind: Read,
		deadline: Instant,
		request: impl FnOnce(String, std::os::fd::BorrowedFd<'_>),
	) -> io::Result<Option<Vec<u8>>> {
		let names = offer
			.data::<Names>()
			.ok_or_else(|| io::Error::other("invalid data offer"))?;
		let Some(name) = kind
			.target(names.lock().iter().map(String::as_str))
			.map(str::to_owned)
		else {
			return Ok(None);
		};
		let (mut read, write) = io::pipe()?;
		request(name, write.as_fd());
		drop(write);
		self.connection.flush().map_err(io::Error::other)?;
		let mut bytes = Vec::new();
		let mut buf = [0; 16384];
		loop {
			wait(read.as_raw_fd(), libc::POLLIN, deadline)?;
			match read.read(&mut buf) {
				Ok(0) => return Ok(Some(bytes)),
				Ok(n) if n > MAX_BYTES - bytes.len() => return Err(too_large()),
				Ok(n) => bytes.extend_from_slice(&buf[..n]),
				Err(err) if err.kind() == io::ErrorKind::Interrupted => {},
				Err(err) => return Err(err),
			}
		}
	}
}

// A reader can stop draining its pipe at any point. Keep dispatching
// cancellation and other requests, and don't change the reader's fd flags.
fn send(fd: OwnedFd, text: Arc<str>) {
	let _ = Builder::new("clipboard-send", Qos::User).spawn(move || -> io::Result<()> {
		let mut file = File::from(fd);
		let mut bytes = text.as_bytes();
		let deadline = Instant::now() + TIMEOUT;
		while !bytes.is_empty() {
			wait(file.as_raw_fd(), libc::POLLOUT, deadline)?;
			match file.write(&bytes[..bytes.len().min(libc::PIPE_BUF)]) {
				Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
				Ok(n) => bytes = &bytes[n..],
				Err(err)
					if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => {},
				Err(err) => return Err(err),
			}
		}
		Ok(())
	});
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
	fn event(
		_: &mut Self,
		_: &WlRegistry,
		_: wl_registry::Event,
		_: &GlobalListContents,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
	}
}
delegate_noop!(State: ignore WlSeat);

type Names = Mutex<Vec<String>>;

// The two data-control protocols have distinct generated proxy types but
// identical events for regular (non-primary) selection transfers.
macro_rules! dispatch {
	($variant:ident) => {
		delegate_noop!(State: Manager);
		impl Dispatch<Device, ()> for State {
			event_created_child!(State, Device, [device::EVT_DATA_OFFER_OPCODE => (Offer, Names::default())]);
			fn event(state: &mut Self, _: &Device, event: device::Event, (): &(), _: &Connection, _: &QueueHandle<Self>) {
				match event {
					device::Event::Selection { id } => state.selection = id.map(super::Offer::$variant),
					device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
					device::Event::Finished => state.finished = true,
					_ => {},
				}
			}
		}
		impl Dispatch<Offer, Names> for State {
			fn event(_: &mut Self, _: &Offer, event: offer::Event, names: &Names, _: &Connection, _: &QueueHandle<Self>) {
				if let offer::Event::Offer { mime_type } = event { names.lock().push(mime_type); }
			}
		}
		impl Dispatch<Source, Arc<str>> for State {
			fn event(state: &mut Self, source: &Source, event: source::Event, text: &Arc<str>, _: &Connection, _: &QueueHandle<Self>) {
				match event {
					source::Event::Send { mime_type, fd } if LINUX_TEXT.contains(&mime_type.as_str()) => send(fd, Arc::clone(text)),
					source::Event::Cancelled => { source.destroy(); state.finished = true; },
					_ => {},
				}
			}
		}
	};
}

mod ext {
	pub(super) use device::ExtDataControlDeviceV1 as Device;
	pub(super) use offer::ExtDataControlOfferV1 as Offer;
	use source::ExtDataControlSourceV1 as Source;
	pub(super) use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1 as Manager;
	use wayland_protocols::ext::data_control::v1::client::{
		ext_data_control_device_v1 as device, ext_data_control_offer_v1 as offer,
		ext_data_control_source_v1 as source,
	};

	use super::*;
	dispatch!(Ext);
}

mod wlr {
	pub(super) use device::ZwlrDataControlDeviceV1 as Device;
	pub(super) use offer::ZwlrDataControlOfferV1 as Offer;
	use source::ZwlrDataControlSourceV1 as Source;
	pub(super) use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1 as Manager;
	use wayland_protocols_wlr::data_control::v1::client::{
		zwlr_data_control_device_v1 as device, zwlr_data_control_offer_v1 as offer,
		zwlr_data_control_source_v1 as source,
	};

	use super::*;
	dispatch!(Wlr);
}
