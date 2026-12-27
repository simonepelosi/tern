//! Reading and writing the relay link's WebSocket messages as futures.
//!
//! `tokio_websockets` streams are a `Stream` and a `Sink`; these spare a
//! dependency on `futures-util` for the calls the link makes.

use std::{future::poll_fn, pin::Pin, task::Poll};

use futures_core::Stream as _;
use futures_sink::Sink as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_websockets::{Error, Message, WebSocketStream};

/// The next message from `ws`; `None` once it closed. Cancel-safe: a
/// message half read stays in the stream.
pub async fn next<S>(ws: &mut WebSocketStream<S>) -> Option<Result<Message, Error>>
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	poll_fn(|cx| Pin::new(&mut *ws).poll_next(cx)).await
}

/// Sends `message` on `ws` and flushes it.
///
/// # Errors
/// When the stream fails or is closed.
pub async fn send<S>(ws: &mut WebSocketStream<S>, message: Message) -> Result<(), Error>
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	poll_fn(|cx| Pin::new(&mut *ws).poll_ready(cx)).await?;
	Pin::new(&mut *ws).start_send(message)?;
	poll_fn(|cx| Pin::new(&mut *ws).poll_flush(cx)).await
}

/// Queues `message` on `ws` without waiting for the stream to take it:
/// [`turn`] writes it.
///
/// # Errors
/// When the stream is closed.
pub fn queue<S>(ws: &mut WebSocketStream<S>, message: Message) -> Result<(), Error>
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	Pin::new(ws).start_send(message)
}

/// What a [`turn`] of a stream brought.
pub enum Turn {
	/// The stream took everything queued.
	Written,
	/// The next message.
	Message(Message),
	/// The stream closed.
	Closed,
}

/// Reads the next message from `ws` and, while `writing`, writes what was
/// [`queue`]d; whichever is done first, so a write the other end does not
/// take holds up no read. Cancel-safe: what is half read or half written
/// stays in the stream.
///
/// # Errors
/// When the stream fails.
pub async fn turn<S>(ws: &mut WebSocketStream<S>, writing: bool) -> Result<Turn, Error>
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	poll_fn(|cx| {
		if writing && let Poll::Ready(written) = Pin::new(&mut *ws).poll_flush(cx) {
			return Poll::Ready(written.map(|()| Turn::Written));
		}
		Pin::new(&mut *ws).poll_next(cx).map(|message| {
			message
				.transpose()
				.map(|m| m.map_or(Turn::Closed, Turn::Message))
		})
	})
	.await
}
