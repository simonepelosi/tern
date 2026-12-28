//! Connections the host makes for a logged-in client, carried over the
//! link: the client opens a bidirectional stream beside control and says
//! where with its first frame ([`Open::Dial`]); the host checks its access
//! policy's `forward` ([`Forward`]; off for a key whose `authorized_keys`
//! entry says `no-port-forwarding`) against every address the name
//! resolves to, connects to the first allowed one that answers and says
//! how that went ([`Opened`]); from then on the stream carries the TCP
//! connection's bytes both ways, each way until its side finishes.
//!
//! Only an authenticated connection reaches here: the host takes these
//! streams once it accepted the login (`super::serve`), never before, and
//! the client opens them only where the acceptance said the service
//! forwards ([`super::Service::forward`]). Browser blocks on a remote
//! host load their pages this way ([`super::pages`]).

use std::io;
#[cfg(hosts)]
use std::time::Duration;

use noq::{RecvStream, SendStream};
use stencil_net::Conn;
use tokio::{
	io::{AsyncRead, AsyncWrite, AsyncWriteExt as _},
	net::TcpStream,
};

#[cfg(hosts)]
use super::access::Forward;
use super::proto::{self, Open, Opened};

/// How long the host waits for a stream's [`Open`] frame.
#[cfg(hosts)]
const OPEN_WAIT: Duration = Duration::from_secs(10);
/// How long the host tries one address before the next.
#[cfg(hosts)]
const CONNECT_WAIT: Duration = Duration::from_secs(10);

/// Opens a stream on `conn` to `host`'s TCP `port`, connected from the
/// host: the stream's halves, once the host connected.
///
/// # Errors
/// The link failed, or the host refused or could not connect
/// ([`io::ErrorKind::ConnectionRefused`], with the host's reason).
pub(super) async fn open(
	conn: &Conn,
	host: &str,
	port: u16,
) -> io::Result<(SendStream, RecvStream)> {
	let (mut send, mut recv) = conn.open_bi().await.map_err(io::Error::other)?;
	let dial = Open::Dial { host: host.to_owned(), port };
	proto::write_msg(&mut send, &dial).await?;
	match proto::read_opened(&mut recv).await? {
		Opened(Ok(())) => Ok((send, recv)),
		Opened(Err(why)) => Err(io::Error::new(io::ErrorKind::ConnectionRefused, why)),
	}
}

/// Serves the streams the client opens on `conn` (each on a task of its
/// own, [`serve`]) as `forward` allows, until the connection ends.
///
/// # Errors
/// When the connection ends.
#[cfg(hosts)]
pub(super) async fn accept(conn: &Conn, forward: Forward) -> io::Result<()> {
	loop {
		let (send, recv) = conn.accept_bi().await.map_err(io::Error::other)?;
		tokio::spawn(tracing::Instrument::instrument(
			serve(send, recv, forward),
			tracing::debug_span!("remote_tunnel"),
		));
	}
}

/// Serves one stream the client opened: reads its [`Open`], connects as
/// `forward` allows, answers, then carries the connection.
#[cfg(hosts)]
async fn serve(mut send: SendStream, mut recv: RecvStream, forward: Forward) {
	let open = match tokio::time::timeout(OPEN_WAIT, proto::read_open(&mut recv)).await {
		Ok(Ok(open)) => open,
		Ok(Err(error)) => {
			tracing::debug!(kind = ?error.kind(), "unreadable stream opening");
			let _ = send.reset(0u32.into());
			return;
		},
		Err(_) => {
			tracing::debug!("no stream opening in time");
			let _ = send.reset(0u32.into());
			return;
		},
	};
	let Open::Dial { host, port } = open;
	let tcp = dial(&host, port, forward).await;
	let answer = Opened(tcp.as_ref().map(|_| ()).map_err(Clone::clone));
	if proto::write_msg(&mut send, &answer).await.is_err() {
		return;
	}
	let Ok(tcp) = tcp else {
		let _ = send.finish();
		return;
	};
	tracing::debug!("forwarded connection open");
	let outcome = splice(tcp, send, recv).await;
	tracing::debug!(error = ?outcome.err().map(|e| e.kind()), "forwarded connection closed");
}

/// Connects to `host`'s TCP `port` at the first of its addresses `forward`
/// allows that answers; `Err` says why not, for the client.
#[cfg(hosts)]
async fn dial(host: &str, port: u16, forward: Forward) -> Result<TcpStream, String> {
	if forward == Forward::Off {
		return Err(String::from("this host forwards no connections for this login"));
	}
	let resolved = stencil_os::lookup(host, port).await.map_err(|e| {
		stencil_i18n::tr!(
			"daemon.remote_tunnel.does_resolve_host",
			host = stencil_i18n::Arg::display(&host),
			e = stencil_i18n::Arg::display(&e),
		)
	})?;
	let allowed: Vec<_> = resolved
		.iter()
		.filter(|addr| forward.allows(addr.ip()))
		.collect();
	if allowed.is_empty() {
		tracing::debug!(resolved = resolved.len(), ?forward, "forwarding refused by the policy");
		return Err(if resolved.is_empty() {
			format!("{host} does not resolve on this host")
		} else {
			format!("this host's access policy does not forward to {host}")
		});
	}
	let mut last = String::new();
	for addr in allowed {
		match tokio::time::timeout(CONNECT_WAIT, TcpStream::connect(addr)).await {
			Ok(Ok(tcp)) => {
				let _ = tcp.set_nodelay(true);
				return Ok(tcp);
			},
			Ok(Err(error)) => last = error.to_string(),
			Err(_) => last = String::from("timed out"),
		}
	}
	Err(stencil_i18n::tr!(
		"daemon.remote_tunnel.connect_host",
		host = stencil_i18n::Arg::display(&host),
		port = stencil_i18n::Arg::display(&port),
		last = stencil_i18n::Arg::display(&last),
	))
}

/// Carries bytes between `tcp` and a stream's halves until both ways
/// finished (each finishing its far side) or either fails.
///
/// # Errors
/// When either side fails.
pub(super) async fn splice(
	tcp: TcpStream,
	mut send: impl AsyncWrite + Unpin,
	mut recv: impl AsyncRead + Unpin,
) -> io::Result<()> {
	let (mut from_tcp, mut to_tcp) = tcp.into_split();
	let up = async {
		tokio::io::copy(&mut from_tcp, &mut send).await?;
		send.shutdown().await
	};
	let down = async {
		tokio::io::copy(&mut recv, &mut to_tcp).await?;
		to_tcp.shutdown().await
	};
	tokio::try_join!(up, down).map(|_| ())
}
