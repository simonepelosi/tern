//! One QUIC connection ([`Conn`]), straight to a peer's UDP address or
//! through the relay ([`PathKind`]); [`BiStream`] makes one bidirectional
//! stream a byte stream.

use std::{
	fmt, io,
	net::SocketAddr,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
	time::Duration,
};

use noq::{
	ConnectionError, PathId, PathStats, RecvStream, SendStream, VarInt,
	crypto::rustls::HandshakeData,
};
use rustls::{NamedGroup, pki_types::CertificateDer};
use tokio::{
	io::{AsyncRead, AsyncWrite, ReadBuf},
	sync::watch,
};

use crate::{NodeId, relay, tls};

/// How a connection has fared ([`Conn::link_stats`]); its `Display` is one
/// log field's worth: `rtt=38ms cwnd=81920 bw=9.6Mbit/s sent=1204224
/// received=48211 lost=3pkt/4356B congestion=1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkStats {
	/// The active path's smoothed round trip (`None`: no path open).
	pub rtt:               Option<Duration>,
	/// The active path's congestion window, in bytes.
	pub cwnd:              u64,
	/// The active path's bandwidth as its congestion controller estimates
	/// it, in bits per second (BBR's; Cubic makes none).
	pub bandwidth:         Option<u64>,
	/// How often the active path's controller backed off for loss or ECN.
	pub congestion_events: u64,
	/// UDP payload bytes sent, over every path the connection had.
	pub sent_bytes:        u64,
	/// UDP payload bytes received, over every path the connection had.
	pub received_bytes:    u64,
	/// QUIC packets declared lost, over every path.
	pub lost_packets:      u64,
	/// Bytes in the packets declared lost, over every path.
	pub lost_bytes:        u64,
}

impl fmt::Display for LinkStats {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.rtt {
			Some(rtt) => write!(f, "rtt={}ms", rtt.as_millis())?,
			None => f.write_str("rtt=-")?,
		}
		write!(f, " cwnd={}", self.cwnd)?;
		if let Some(bits) = self.bandwidth {
			// Tenths of a megabit, in integers: 9_612_345 → 9.6.
			let tenths = bits / 100_000;
			write!(f, " bw={}.{}Mbit/s", tenths / 10, tenths % 10)?;
		}
		write!(
			f,
			" sent={} received={} lost={}pkt/{}B congestion={}",
			self.sent_bytes,
			self.received_bytes,
			self.lost_packets,
			self.lost_bytes,
			self.congestion_events
		)
	}
}

/// A QUIC connection: direct, or relayed when its peer's address is a
/// relayed peer's synthetic one ([`relay::is_relayed`]).
///
/// A connection made through [`crate::direct::Direct`] may hold several
/// paths (the relayed one, direct ones found later) and moves between them
/// as one is selected ([`Conn::path`], [`Conn::path_changes`]); one made
/// from a bare noq connection ([`From`]) follows its handshake's path.
#[derive(Clone)]
pub struct Conn {
	/// The QUIC connection.
	quic:  noq::Connection,
	/// Which path carries it.
	paths: Arc<PathState>,
}

/// The path carrying a connection now ([`Conn::path_changes`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivePath {
	/// Direct or through the relay.
	pub kind:      PathKind,
	/// The peer's UDP address on it (`None` through the relay: a relayed
	/// peer's synthetic address means nothing outside this process).
	pub addr:      Option<SocketAddr>,
	/// Its round trip when it was selected.
	pub rtt:       Option<Duration>,
	/// The path.
	pub(crate) id: PathId,
}

impl ActivePath {
	/// Path `id` of `quic` as it is now.
	pub(crate) fn of(quic: &noq::Connection, id: PathId) -> Self {
		let remote = quic.path(id).and_then(|path| path.remote_address().ok());
		let relayed = remote.is_some_and(relay::is_relayed);
		Self {
			kind: if relayed {
				PathKind::Relayed
			} else {
				PathKind::Direct
			},
			addr: remote.filter(|_| !relayed),
			rtt: quic.rtt(id),
			id,
		}
	}
}

/// Which path carries a connection, shared by its handles and the task
/// that selects it.
pub struct PathState {
	/// Whether a task selects the path (else it is the handshake's, read
	/// each time).
	live:           bool,
	/// The selected path.
	pub active:     watch::Sender<ActivePath>,
	/// Set once the application authorised the peer
	/// ([`Conn::advertise_direct`]).
	pub advertise:  watch::Sender<bool>,
	/// Preferred keep-alive interval for the selected path.
	pub keep_alive: watch::Sender<Duration>,
}

impl PathState {
	/// The state of a connection whose path a task selects, starting on
	/// `active`.
	pub fn live(active: ActivePath) -> Self {
		Self {
			live:       true,
			active:     watch::channel(active).0,
			advertise:  watch::channel(false).0,
			keep_alive: watch::channel(tls::KEEP_ALIVE).0,
		}
	}

	/// The state of a connection on its handshake's path.
	fn fixed(quic: &noq::Connection) -> Self {
		let active = ActivePath::of(quic, PathId::ZERO);
		Self {
			live:       false,
			active:     watch::channel(active).0,
			advertise:  watch::channel(false).0,
			keep_alive: watch::channel(tls::KEEP_ALIVE).0,
		}
	}
}

impl From<noq::Connection> for Conn {
	/// `quic` on its handshake's path.
	fn from(quic: noq::Connection) -> Self {
		let paths = Arc::new(PathState::fixed(&quic));
		Self { quic, paths }
	}
}

impl fmt::Debug for Conn {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Conn")
			.field("id", &self.stable_id())
			.field("path", &self.active())
			.finish()
	}
}

impl Conn {
	/// `quic` with the path state `paths` a task keeps.
	pub(crate) const fn with_paths(quic: noq::Connection, paths: Arc<PathState>) -> Self {
		Self { quic, paths }
	}

	/// Its path state, which a weak handle keeps beside the connection's.
	#[cfg(feature = "server")]
	pub(crate) const fn path_state(&self) -> &Arc<PathState> {
		&self.paths
	}

	/// The path carrying the connection now.
	pub fn active(&self) -> ActivePath {
		if self.paths.live {
			*self.paths.active.borrow()
		} else {
			ActivePath::of(&self.quic, PathId::ZERO)
		}
	}

	/// A receiver of the path carrying the connection, which changes as
	/// direct paths validate and fall silent (a connection on its
	/// handshake's path never changes it).
	pub fn path_changes(&self) -> watch::Receiver<ActivePath> {
		self.paths.active.subscribe()
	}

	/// Tells the connection's direct-path task that the peer is authorised:
	/// the acceptor advertises its candidates from now on. What an
	/// accepting application calls after its own authentication; nothing
	/// for a connection without such a task.
	pub fn advertise_direct(&self) {
		self.paths.advertise.send_replace(true);
	}

	/// Sets the keep-alive interval on the active path (and notifies the
	/// direct-path manager, if running, so newly selected paths honour the
	/// same cadence). `None` restores [`tls::KEEP_ALIVE`].
	pub fn set_keep_alive_interval(&self, interval: Option<Duration>) {
		let target = interval.unwrap_or(tls::KEEP_ALIVE);
		self.paths.keep_alive.send_replace(target);
		let id = self.active().id;
		if let Some(path) = self.quic.path(id) {
			let _ = path.set_keep_alive_interval(Some(target));
		}
	}

	/// Sends an immediate QUIC `PING` on the active path, prompting an ACK
	/// and rearming the path's keep-alive timer with the current interval.
	pub fn ping(&self) {
		let id = self.active().id;
		if let Some(path) = self.quic.path(id) {
			let _ = path.ping();
		}
	}

	/// The noq connection, for what this type does not wrap.
	pub const fn quic(&self) -> &noq::Connection {
		&self.quic
	}

	/// Opens a bidirectional stream.
	pub async fn open_bi(&self) -> Result<(SendStream, RecvStream), ConnectionError> {
		self.quic.open_bi().await
	}

	/// Opens a unidirectional stream.
	pub async fn open_uni(&self) -> Result<SendStream, ConnectionError> {
		self.quic.open_uni().await
	}

	/// The next bidirectional stream the peer opens.
	pub async fn accept_bi(&self) -> Result<(SendStream, RecvStream), ConnectionError> {
		self.quic.accept_bi().await
	}

	/// The next unidirectional stream the peer opens.
	pub async fn accept_uni(&self) -> Result<RecvStream, ConnectionError> {
		self.quic.accept_uni().await
	}

	/// Sets how many streams of each kind the peer may open at once.
	pub fn set_stream_limits(&self, bidi: u32, uni: u32) {
		self
			.quic
			.set_max_concurrent_bi_streams(VarInt::from_u32(bidi));
		self
			.quic
			.set_max_concurrent_uni_streams(VarInt::from_u32(uni));
	}

	/// Closes the connection with an application `code` and `reason`.
	pub fn close(&self, code: u32, reason: &[u8]) {
		self.quic.close(VarInt::from_u32(code), reason);
	}

	/// Why the connection closed, once it has.
	pub fn close_reason(&self) -> Option<ConnectionError> {
		self.quic.close_reason()
	}

	/// The round-trip time of the path carrying the connection.
	pub fn rtt(&self) -> Option<Duration> {
		self.quic.rtt(self.active().id)
	}

	/// The counters of the path carrying the connection: its MTU,
	/// datagrams and bytes each way, congestion window, losses; for
	/// diagnosing a slow or lossy path.
	pub fn path_stats(&self) -> Option<PathStats> {
		self.quic.path_stats(self.active().id)
	}

	/// A summary of how the connection has fared, for a log line: its
	/// totals over every path it had, and the active path's round trip,
	/// congestion window, bandwidth estimate and congestion events
	/// ([`LinkStats`]).
	pub fn link_stats(&self) -> LinkStats {
		let total = self.quic.stats();
		let path = self.path_stats();
		LinkStats {
			rtt:               path.map(|path| path.rtt),
			cwnd:              path.map_or(0, |path| path.cwnd),
			bandwidth:         path.and_then(|path| path.bandwidth_estimate),
			congestion_events: path.map_or(0, |path| path.congestion_events),
			sent_bytes:        total.udp_tx.bytes,
			received_bytes:    total.udp_rx.bytes,
			lost_packets:      total.lost_packets,
			lost_bytes:        total.lost_bytes,
		}
	}

	/// An id that stays the connection's for its life (addresses and
	/// connection ids change): to tell connections apart.
	pub fn stable_id(&self) -> usize {
		self.quic.stable_id()
	}

	/// How many datagrams the connection has received: a count that stands
	/// still while the peer is not heard.
	pub fn received(&self) -> u64 {
		self.quic.stats().udp_rx.datagrams
	}

	/// How many stream frames the connection has received: a count that
	/// moves only while the peer sends data, not keep-alives.
	pub fn streamed(&self) -> u64 {
		self.quic.stats().frame_rx.stream
	}

	/// Fills `output` with TLS keying material for `label` (RFC 5705);
	/// false before the handshake completed.
	pub fn export_keying_material(&self, output: &mut [u8], label: &[u8], context: &[u8]) -> bool {
		self
			.quic
			.export_keying_material(output, label, context)
			.is_ok()
	}

	/// Resolves once the connection is closed, with why.
	pub async fn closed(&self) -> ConnectionError {
		self.quic.closed().await
	}

	/// The ALPN protocol the handshake agreed on (`None` before it did, or
	/// without one).
	pub fn alpn(&self) -> Option<Vec<u8>> {
		self.handshake_data()?.protocol
	}

	/// The key exchange the handshake agreed on (`None` before it did):
	/// X25519MLKEM768, or X25519 with a peer from before it.
	pub fn key_exchange(&self) -> Option<NamedGroup> {
		self.handshake_data()?.negotiated_key_exchange_group
	}

	/// What the TLS handshake agreed on.
	fn handshake_data(&self) -> Option<Box<HandshakeData>> {
		self.quic.handshake_data()?.downcast().ok()
	}

	/// The peer's UDP address on the path carrying the connection; `None`
	/// through the relay (a relayed peer's synthetic address means nothing
	/// outside this process) or once the path is closed.
	pub fn remote_addr(&self) -> Option<SocketAddr> {
		self.active().addr
	}

	/// The path the connection's packets take now: through the relay when
	/// its peer's address is a synthetic one, else direct.
	pub fn path(&self) -> PathKind {
		self.active().kind
	}

	/// The peer node the handshake proved: the hybrid or Ed25519 key of
	/// the certificate the peer presented (`None` without one, or for
	/// another kind of key).
	pub fn peer_node(&self) -> Option<NodeId> {
		tls::cert_node(&self.peer_cert()?)
	}

	/// The legacy Ed25519 node that vouches for the peer's hybrid key in its
	/// certificate (a valid alias), while legacy keys are accepted under
	/// `legacy_until` ([`crate::tls::TlsOpts::legacy_until`]): a peer known by
	/// that id is this one, now known by [`Conn::peer_node`].
	pub fn peer_alias(&self, legacy_until: u64) -> Option<NodeId> {
		let cert = self.peer_cert()?;
		tls::cert_alias(&cert, tls::cert_node(&cert)?, crate::legacy_accepted(legacy_until))
	}

	/// The certificate the peer presented in the handshake.
	fn peer_cert(&self) -> Option<CertificateDer<'static>> {
		let certs = self
			.quic
			.peer_identity()?
			.downcast::<Vec<CertificateDer<'static>>>()
			.ok()?;
		(*certs).into_iter().next()
	}
}

/// One bidirectional stream as a single [`AsyncRead`] + [`AsyncWrite`].
///
/// So code written for a byte stream (a WebSocket or HTTP library) runs over
/// it unchanged: reads come from [`BiStream::recv`], writes go to
/// [`BiStream::send`].
#[derive(Debug)]
pub struct BiStream {
	/// The half written to.
	pub send: SendStream,
	/// The half read from.
	pub recv: RecvStream,
}

impl AsyncRead for BiStream {
	fn poll_read(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		AsyncRead::poll_read(Pin::new(&mut self.get_mut().recv), cx, buf)
	}
}

impl AsyncWrite for BiStream {
	fn poll_write(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<io::Result<usize>> {
		AsyncWrite::poll_write(Pin::new(&mut self.get_mut().send), cx, buf)
	}

	fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().send), cx)
	}

	fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().send), cx)
	}
}

/// The path a QUIC connection's packets take: what `doctor` and status
/// output show per connection, and what a peer event reports on connect.
///
/// Text (`Display`, `<&str>::from`): `direct`, `relayed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "kebab-case")]
pub enum PathKind {
	/// UDP straight to an address the dialer named: LAN, public, Tailscale
	/// or Cloudflare Mesh.
	Direct,
	/// Through the Stencil relay (the node's relay link).
	Relayed,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn paths_are_named_in_kebab_case() {
		let names: Vec<&str> = [PathKind::Direct, PathKind::Relayed]
			.into_iter()
			.map(<&str>::from)
			.collect();
		assert_eq!(names, ["direct", "relayed"]);
		assert_eq!(PathKind::Relayed.to_string(), "relayed");
	}

	/// A link's stats read as one log field.
	#[test]
	fn link_stats_read_as_one_log_field() {
		let stats = LinkStats {
			rtt:               Some(Duration::from_micros(38_400)),
			cwnd:              81_920,
			bandwidth:         Some(9_612_345),
			congestion_events: 1,
			sent_bytes:        1_204_224,
			received_bytes:    48_211,
			lost_packets:      3,
			lost_bytes:        4_356,
		};
		assert_eq!(
			stats.to_string(),
			"rtt=38ms cwnd=81920 bw=9.6Mbit/s sent=1204224 received=48211 lost=3pkt/4356B \
			 congestion=1"
		);
		assert_eq!(
			LinkStats::default().to_string(),
			"rtt=- cwnd=0 sent=0 received=0 lost=0pkt/0B congestion=0"
		);
	}
}
