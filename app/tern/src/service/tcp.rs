//! The TCP connections of Tern's requests to Stencil ([`super::http_agent`]):
//! ureq's own, but for the socket options it sets on the way.
//!
//! ureq turns `TCP_NODELAY` on after connecting and, before every read and
//! write, sets the socket's timeout to what is left of the request's budget,
//! which shrinks each time (a `setsockopt` per read). macOS refuses socket
//! options with EINVAL once the connection has gone (a reset from the far end
//! or anything in between), so such a request failed with "Invalid argument
//! (os error 22)" instead of reading the answer already received or naming
//! the reset. Here a refused option is skipped: the read or write after it
//! returns what is buffered, the end or the connection's own error at once,
//! and the timeout set before still bounds it.

use std::{
	fmt,
	io::{self, Read as _, Write as _},
	net::TcpStream,
	time::{Duration, Instant},
};

use ureq::unversioned::transport::{
	Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
	RustlsConnector, Transport,
};

/// The least time an address gets to answer while others wait their turn.
const MIN_SHARE: Duration = Duration::from_millis(10);

/// ureq's default chain (a configured CONNECT proxy, TCP, then rustls)
/// with [`Tcp`] for its TCP.
pub(super) fn connector() -> impl Connector {
	().chain(ConnectProxyConnector::default())
		.chain(Tcp)
		.chain(RustlsConnector::default())
}

/// Connects to the request's resolved addresses in turn ([`dial`]).
#[derive(Debug)]
struct Tcp;

impl<In: Transport> Connector<In> for Tcp {
	type Out = Either<In, Link>;

	fn connect(
		&self,
		details: &ConnectionDetails,
		chained: Option<In>,
	) -> Result<Option<Self::Out>, ureq::Error> {
		// A proxy's tunnel, made earlier in the chain, is the connection.
		if let Some(chained) = chained {
			return Ok(Some(Either::A(chained)));
		}
		let config = details.config;
		let stream = dial(details)?;
		if config.no_delay()
			&& let Err(error) = stream.set_nodelay(true)
		{
			refused(error)?;
		}
		Ok(Some(Either::B(Link {
			stream,
			buffers: LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size()),
			read: None,
			write: None,
		})))
	}
}

/// Connects to the first of the request's addresses that answers in time,
/// as ureq does: each gets half the time left (the last all of it), and one
/// that refuses, can't be reached or doesn't answer in its share hands over
/// to the next. The last one's failure is the request's.
fn dial(details: &ConnectionDetails) -> Result<TcpStream, ureq::Error> {
	let timeout = details.timeout;
	let deadline = timeout
		.not_zero()
		.and_then(|after| Instant::now().checked_add(*after));
	let count = details.addrs.len();
	let mut failed = None;
	for (i, addr) in details.addrs.iter().enumerate() {
		let attempt = match deadline {
			Some(deadline) => {
				let left = deadline.saturating_duration_since(Instant::now());
				if left.is_zero() {
					return Err(ureq::Error::Timeout(timeout.reason));
				}
				let share = if i + 1 == count {
					left
				} else {
					(left / 2).max(MIN_SHARE.min(left))
				};
				TcpStream::connect_timeout(addr, share)
			},
			None => TcpStream::connect(addr),
		};
		match attempt {
			Ok(stream) => return Ok(stream),
			Err(error) if next_address(&error) => {
				tracing::debug!(%addr, error = %error, "could not connect; trying the next address");
				failed = Some(error);
			},
			Err(error) => return Err(error.into()),
		}
	}
	Err(failed.map_or_else(
		|| {
			io::Error::new(
				io::ErrorKind::ConnectionRefused,
				stencil_i18n::tr!("cli.account_tcp.connection_refused").into_owned(),
			)
			.into()
		},
		|error| failure(error, timeout),
	))
}

/// Whether a failed connect concerns only the address tried: it refused,
/// the network has no route to it (an IPv6 address on a network without
/// IPv6), or it didn't answer in its share.
fn next_address(error: &io::Error) -> bool {
	// A VPN or firewall on Windows refuses an address family with WSAEACCES.
	#[cfg(windows)]
	if error.raw_os_error() == Some(10013) {
		return true;
	}
	matches!(
		error.kind(),
		io::ErrorKind::ConnectionRefused
			| io::ErrorKind::HostUnreachable
			| io::ErrorKind::NetworkUnreachable
			| io::ErrorKind::AddrNotAvailable
			| io::ErrorKind::TimedOut
			| io::ErrorKind::WouldBlock
	)
}

/// `error` from a socket as ureq reports it: a socket timeout is the
/// request's `timeout`.
fn failure(error: io::Error, timeout: NextTimeout) -> ureq::Error {
	if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
		ureq::Error::Timeout(timeout.reason)
	} else {
		ureq::Error::Io(error)
	}
}

/// A socket option the socket refused: nothing to worry about when it is
/// EINVAL (the connection has gone, macOS), the error otherwise.
fn refused(error: io::Error) -> Result<(), ureq::Error> {
	if error.kind() == io::ErrorKind::InvalidInput {
		tracing::debug!(error = %error, "socket option refused; the connection has gone");
		Ok(())
	} else {
		Err(error.into())
	}
}

/// A TCP connection for ureq whose socket timeouts follow the request's
/// budget, keeping the one before when the socket refuses a new one.
struct Link {
	stream:  TcpStream,
	buffers: LazyBuffers,
	/// The read timeout set last.
	read:    Option<Duration>,
	/// The write timeout set last.
	write:   Option<Duration>,
}

impl Transport for Link {
	fn buffers(&mut self) -> &mut dyn Buffers {
		&mut self.buffers
	}

	fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
		limit(&self.stream, timeout, &mut self.write, TcpStream::set_write_timeout)?;
		let output = &self.buffers.output()[..amount];
		self
			.stream
			.write_all(output)
			.map_err(|error| failure(error, timeout))
	}

	fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
		limit(&self.stream, timeout, &mut self.read, TcpStream::set_read_timeout)?;
		let input = self.buffers.input_append_buf();
		let n = self
			.stream
			.read(input)
			.map_err(|error| failure(error, timeout))?;
		self.buffers.input_appended(n);
		Ok(n > 0)
	}

	fn is_open(&mut self) -> bool {
		// Idle and open: nothing to read, and no end either.
		if self.stream.set_nonblocking(true).is_err() {
			return false;
		}
		let idle = matches!(
			self.stream.read(&mut [0]),
			Err(error) if error.kind() == io::ErrorKind::WouldBlock
		);
		idle && self.stream.set_nonblocking(false).is_ok()
	}
}

impl fmt::Debug for Link {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Link")
			.field("peer", &self.stream.peer_addr().ok())
			.finish_non_exhaustive()
	}
}

/// Gives `stream` the timeout `timeout` leaves with `set`, when it differs
/// from the one set last (`last`); a socket that refuses it keeps the one
/// before ([`refused`]).
fn limit(
	stream: &TcpStream,
	timeout: NextTimeout,
	last: &mut Option<Duration>,
	set: fn(&TcpStream, Option<Duration>) -> io::Result<()>,
) -> Result<(), ureq::Error> {
	let next = timeout.not_zero().map(|after| *after);
	if next == *last {
		return Ok(());
	}
	if let Err(error) = set(stream, next) {
		return refused(error);
	}
	*last = next;
	Ok(())
}

#[cfg(all(test, unix))]
mod tests {
	use std::{net::TcpListener, os::fd::AsRawFd as _};

	use ureq::{Timeout, unversioned::transport::time};

	use super::*;

	/// A peer that answers and then resets the connection: what it sent is
	/// still read once the reset is in, though macOS then refuses the read's
	/// new socket timeout.
	#[test]
	fn reads_an_answer_the_peer_reset_after() {
		let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
		let stream = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
		let (mut peer, _) = listener.accept().expect("accept");
		peer.write_all(b"hello").expect("answer");
		let linger = libc::linger { l_onoff: 1, l_linger: 0 };
		let size = libc::socklen_t::try_from(size_of::<libc::linger>()).expect("size");
		// SAFETY: sets SO_LINGER on `peer`'s open socket from `linger`, which
		// outlives the call and is `size` bytes; closing it then resets.
		let set = unsafe {
			libc::setsockopt(
				peer.as_raw_fd(),
				libc::SOL_SOCKET,
				libc::SO_LINGER,
				(&raw const linger).cast(),
				size,
			)
		};
		assert_eq!(set, 0, "{}", io::Error::last_os_error());
		drop(peer);
		// The reset is in once the socket reports it.
		let until = Instant::now() + Duration::from_secs(5);
		while stream.take_error().expect("socket error").is_none() {
			assert!(Instant::now() < until, "no reset arrived");
			std::thread::sleep(Duration::from_millis(5));
		}
		let mut link = Link { stream, buffers: LazyBuffers::new(64, 64), read: None, write: None };
		let timeout = NextTimeout {
			after:     time::Duration::from_secs(5),
			reason:    Timeout::Global,
			per_read:  None,
			per_write: None,
		};
		assert!(link.await_input(timeout).expect("reads what arrived"));
		assert_eq!(link.buffers().input(), b"hello");
	}
}
