//! Prefer GNOME's suspend-only inhibitor, then use logind on other desktops.

use std::{future::poll_fn, io, pin::pin, time::Duration};

use stencil_thread::Qos;
use tokio::time::timeout;
use zbus::{
	Address, Connection, OwnedFd, address::Transport, connection::Builder, names::OwnedUniqueName,
};

const APP: &str = env!("CARGO_PKG_NAME");
const GNOME: &str = "org.gnome.SessionManager";
const GNOME_PATH: &str = "/org/gnome/SessionManager";
const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_MANAGER: &str = "org.freedesktop.login1.Manager";
/// GNOME's `GSM_INHIBITOR_FLAG_SUSPEND`, without idle, logout or any other
/// flags.
const GNOME_SUSPEND: u32 = 1 << 2;
/// The entire attempt on each bus, including connection, authentication and
/// replies.
const TIMEOUT: Duration = Duration::from_secs(2);

pub(super) enum Inhibitor {
	// GNOME removes inhibitors when the requesting bus name disappears. Give the
	// inhibitor its own connection so drop (or process exit) is enough to
	// release it.
	Gnome { _connection: Connection },
	// logind holds the lock only while this descriptor is open.
	Logind { _fd: OwnedFd },
}

pub(super) async fn inhibit(reason: &str) -> io::Result<Inhibitor> {
	// Keep the socket reader on a runtime that outlives the acquisition caller.
	// Enter it per poll so no runtime context is held across suspension.
	let runtime = crate::io(Qos::User);
	let mut operation =
		pin!(inhibit_on(reason, local_bus(Address::session()), || { local_bus(Address::system()) }));
	poll_fn(|cx| {
		let _entered = runtime.enter();
		operation.as_mut().poll(cx)
	})
	.await
}

fn local_bus(address: zbus::Result<Address>) -> zbus::Result<Builder<'static>> {
	let address = address?;
	if !matches!(address.transport(), Transport::Unix(_)) {
		return Err(zbus::Error::Unsupported);
	}
	Ok(Builder::address(address))
}

async fn inhibit_on(
	reason: &str,
	session: zbus::Result<Builder<'static>>,
	system: impl FnOnce() -> zbus::Result<Builder<'static>>,
) -> io::Result<Inhibitor> {
	match timeout(TIMEOUT, async { gnome(session?, reason).await }).await {
		Ok(Ok(connection)) => return Ok(Inhibitor::Gnome { _connection: connection }),
		Ok(Err(error)) => tracing::debug!(%error, "GNOME suspend inhibitor unavailable"),
		Err(error) => tracing::debug!(%error, "GNOME suspend inhibitor timed out"),
	}
	let fd = timeout(TIMEOUT, async { logind(system()?, reason).await })
		.await?
		.map_err(io::Error::other)?;
	Ok(Inhibitor::Logind { _fd: fd })
}

/// Resolve an already-running service so sending to it cannot auto-start
/// anything.
async fn owner(bus: &Connection, service: &str) -> zbus::Result<OwnedUniqueName> {
	const DBUS: &str = "org.freedesktop.DBus";
	let reply = bus
		.call_method(Some(DBUS), "/org/freedesktop/DBus", Some(DBUS), "GetNameOwner", &service)
		.await?;
	reply.body().deserialize()
}

async fn gnome(builder: Builder<'_>, reason: &str) -> zbus::Result<Connection> {
	let bus = builder.build().await?;
	let owner = owner(&bus, GNOME).await?;
	let reply = bus
		.call_method(
			Some(owner.as_str()),
			GNOME_PATH,
			Some(GNOME),
			"Inhibit",
			&(APP, 0_u32, reason, GNOME_SUSPEND),
		)
		.await?;
	let _: u32 = reply.body().deserialize()?;
	Ok(bus)
}

async fn logind(builder: Builder<'_>, reason: &str) -> zbus::Result<OwnedFd> {
	let bus = builder.build().await?;
	let owner = owner(&bus, LOGIND).await?;
	// Sleep-only block mode can also stop manual suspend until released or
	// overridden. Delay mode expires mid-suspend, and block-weak can let
	// same-user desktop auto-suspend requests bypass the lock.
	let reply = bus
		.call_method(
			Some(owner.as_str()),
			LOGIND_PATH,
			Some(LOGIND_MANAGER),
			"Inhibit",
			&("sleep", APP, reason, "block"),
		)
		.await?;
	reply.body().deserialize()
}

#[cfg(test)]
mod tests {
	use std::{io::Read, os::unix::net::UnixStream, pin::Pin};

	use tokio::task::JoinHandle;
	use zbus::{Guid, Message, MessageStream, export::futures_core::Stream as _};

	use super::*;

	const REASON: &str = "Remote input is active";
	const OWNER: &str = ":1.8";

	/// The private D-Bus peer speaks just enough bus protocol to route Inhibit.
	/// Tests use socketpairs rather than modifying process-global bus addresses.
	fn serve_bus<F>(
		server: UnixStream,
		serve: impl FnOnce(Connection, MessageStream) -> F + Send + 'static,
	) -> JoinHandle<()>
	where
		F: Future<Output = ()> + Send + 'static,
	{
		tokio::spawn(async move {
			let mut inbox = Builder::unix_stream(server)
				.server(Guid::generate())
				.p2p()
				.build_message_stream()
				.await
				.unwrap();
			let bus = Connection::from(&inbox);
			let hello = next(&mut inbox).await.unwrap().unwrap();
			assert_eq!(hello.header().member().unwrap().as_str(), "Hello");
			bus.reply(&hello.header(), &":1.7").await.unwrap();
			serve(bus, inbox).await;
		})
	}

	async fn next(inbox: &mut MessageStream) -> Option<zbus::Result<Message>> {
		poll_fn(|cx| Pin::new(&mut *inbox).poll_next(cx)).await
	}

	async fn lookup(inbox: &mut MessageStream, service: &str) -> Message {
		let request = next(inbox).await.unwrap().unwrap();
		assert_eq!(request.header().member().unwrap().as_str(), "GetNameOwner");
		assert_eq!(request.body().deserialize::<&str>().unwrap(), service);
		request
	}

	async fn acquire(
		bus: &Connection,
		inbox: &mut MessageStream,
		service: &str,
		path: &str,
		interface: &str,
	) -> Message {
		let request = lookup(inbox, service).await;
		bus.reply(&request.header(), &OWNER).await.unwrap();
		let request = next(inbox).await.unwrap().unwrap();
		let header = request.header();
		assert_eq!(header.destination().unwrap().as_str(), OWNER);
		assert_eq!(header.path().unwrap().as_str(), path);
		assert_eq!(header.interface().unwrap().as_str(), interface);
		assert_eq!(header.member().unwrap().as_str(), "Inhibit");
		request
	}

	#[tokio::test]
	async fn gnome_reserves_only_suspend_and_releases_when_the_connection_closes() {
		let (client, peer) = UnixStream::pair().unwrap();
		let mut observer = peer.try_clone().unwrap();
		let server = serve_bus(peer, |bus, mut inbox| async move {
			let request = acquire(&bus, &mut inbox, GNOME, GNOME_PATH, GNOME).await;
			let body = request.body();
			let (app, window, reason, flags): (&str, u32, &str, u32) = body.deserialize().unwrap();
			assert!(!app.is_empty());
			assert_eq!((window, reason, flags), (0, REASON, 4));
			bus.reply(&request.header(), &42_u32).await.unwrap();
			assert!(!matches!(next(&mut inbox).await, Some(Ok(_))), "expected disconnect");
		});
		let guard = inhibit_on(REASON, Ok(Builder::unix_stream(client)), || {
			panic!("GNOME already granted the inhibitor")
		})
		.await
		.unwrap();
		observer.set_nonblocking(true).unwrap();
		assert_eq!(observer.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
		drop(guard);
		timeout(TIMEOUT, server)
			.await
			.expect("client disconnected")
			.unwrap();
	}

	async fn assert_logind_fallback(gnome_present: bool) {
		let (session, gnome_peer) = UnixStream::pair().unwrap();
		let gnome_server = serve_bus(gnome_peer, move |bus, mut inbox| async move {
			let (request, error) = if gnome_present {
				let request = acquire(&bus, &mut inbox, GNOME, GNOME_PATH, GNOME).await;
				(request, "org.gnome.SessionManager.GeneralError")
			} else {
				let request = lookup(&mut inbox, GNOME).await;
				(request, "org.freedesktop.DBus.Error.NameHasNoOwner")
			};
			bus.reply_error(&request.header(), error, &"not available")
				.await
				.unwrap();
			assert!(!matches!(next(&mut inbox).await, Some(Ok(_))), "expected disconnect");
		});
		let (mut observer, writer) = UnixStream::pair().unwrap();
		observer.set_nonblocking(true).unwrap();
		let (system, logind_peer) = UnixStream::pair().unwrap();
		let logind_server = serve_bus(logind_peer, move |bus, mut inbox| async move {
			let request = acquire(&bus, &mut inbox, LOGIND, LOGIND_PATH, LOGIND_MANAGER).await;
			let body = request.body();
			let (what, who, why, mode): (&str, &str, &str, &str) = body.deserialize().unwrap();
			assert!(!who.is_empty());
			assert_eq!((what, why, mode), ("sleep", REASON, "block"));
			bus.reply(&request.header(), &OwnedFd::from(std::os::fd::OwnedFd::from(writer)))
				.await
				.unwrap();
		});
		let guard =
			inhibit_on(REASON, Ok(Builder::unix_stream(session)), || Ok(Builder::unix_stream(system)))
				.await
				.unwrap();
		timeout(TIMEOUT, gnome_server)
			.await
			.expect("GNOME client disconnected")
			.unwrap();
		logind_server.await.unwrap();
		assert_eq!(observer.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
		drop(guard);
		assert_eq!(observer.read(&mut [0]).unwrap(), 0, "drop closes the lock descriptor");
	}

	#[tokio::test]
	async fn when_gnome_is_absent_logind_holds_a_sleep_only_lock_until_drop() {
		assert_logind_fallback(false).await;
	}

	#[tokio::test]
	async fn when_gnome_refuses_logind_holds_a_sleep_only_lock_until_drop() {
		assert_logind_fallback(true).await;
	}
}
