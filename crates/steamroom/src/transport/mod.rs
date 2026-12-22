/// Serializable packet capture format for recording and replaying sessions.
pub mod capture;
mod progress;
/// Wrap a transport to record all packets to a capture file.
pub mod recording;
/// Replay a previously captured session for deterministic testing.
pub mod replay;
/// TCP transport with VT01 framing and session cipher.
pub mod tcp;
/// WebSocket transport over TLS.
pub mod websocket;

use crate::error::ConnectionError;
use crate::error::Error;
use bytes::Bytes;
use std::time::Duration;

/// How long opening a connection may take: SteamKit's default
/// `ConnectionTimeout`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

async fn connect_in_time<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    tokio::time::timeout(CONNECT_TIMEOUT, work)
        .await
        .map_err(|_| {
            ConnectionError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connecting to Steam took too long",
            ))
        })?
}

pub trait Transport: Send + Sync + 'static {
    fn send(
        &self,
        payload: &[u8],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>> + Send + '_>>;

    fn recv(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Bytes, Error>> + Send + '_>>;

    /// False for a transport that plays back a recorded session. A logged-in
    /// client reads a live connection all the time and sends heartbeats on
    /// it. It reads a recording only while a call waits for an answer,
    /// because reading ahead would use up the answers to later calls.
    fn is_live(&self) -> bool {
        true
    }

    /// When the newest part of a message arrived that is still incomplete or
    /// took more than one read. A call waits longer while its answer may be
    /// on the way. `None` for a transport that cannot tell.
    fn last_progress(&self) -> Option<tokio::time::Instant> {
        None
    }
}
