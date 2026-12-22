use super::Transport;
use super::progress::Progress;
use super::progress::Watched;
use crate::connection::CmServer;
use crate::error::ConnectionError;
use crate::error::Error;
use bytes::Bytes;
use futures_util::SinkExt;
use futures_util::StreamExt;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::client_async_tls;
use tokio_tungstenite::tungstenite::Message;

type WsStream<S> =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<Watched<S>>>;

pub struct WebSocketTransport<S = TcpStream> {
    sink: Mutex<futures_util::stream::SplitSink<WsStream<S>, Message>>,
    stream: Mutex<futures_util::stream::SplitStream<WsStream<S>>>,
    progress: Arc<Progress>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WebSocketTransport<S> {
    fn new(ws: WsStream<S>, progress: Arc<Progress>) -> Self {
        let (sink, stream) = ws.split();
        Self {
            sink: Mutex::new(sink),
            stream: Mutex::new(stream),
            progress,
        }
    }
}

impl WebSocketTransport {
    pub async fn connect(server: &CmServer) -> Result<Self, Error> {
        super::connect_in_time(Self::open(server)).await
    }

    async fn open(server: &CmServer) -> Result<Self, Error> {
        let (host, port) = match &server.addr {
            crate::connection::CmServerAddr::Dns { host, port } => (host.clone(), *port),
            crate::connection::CmServerAddr::Resolved(addr) => (addr.ip().to_string(), addr.port()),
        };

        let url = format!("wss://{host}:{port}/cmsocket/");
        tracing::debug!("websocket connecting to {url}");
        crate::tls::ensure_crypto_provider();

        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(ConnectionError::Io)?;
        let (tcp, progress) = Watched::new(tcp);
        let (ws, _) = client_async_tls(&url, tcp).await.map_err(|e| {
            ConnectionError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                e,
            ))
        })?;
        Ok(Self::new(ws, progress))
    }
}

impl<S> Transport for WebSocketTransport<S>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    fn send(
        &self,
        payload: &[u8],
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), Error>> + Send + '_>> {
        let msg = Message::Binary(payload.to_vec().into());
        Box::pin(async move {
            self.sink.lock().await.send(msg).await.map_err(|e| {
                ConnectionError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, e))
            })?;
            Ok(())
        })
    }

    fn recv(&self) -> Pin<Box<dyn std::future::Future<Output = Result<Bytes, Error>> + Send + '_>> {
        Box::pin(async move {
            loop {
                let mut stream = self.stream.lock().await;
                let msg = self
                    .progress
                    .watch(stream.next())
                    .await
                    .ok_or(ConnectionError::Disconnected)?
                    .map_err(|e| {
                        ConnectionError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, e))
                    })?;

                match msg {
                    Message::Binary(data) => return Ok(Bytes::from(data.to_vec())),
                    Message::Close(_) => return Err(ConnectionError::Disconnected.into()),
                    _ => continue, // skip ping/pong/text
                }
            }
        })
    }

    fn last_progress(&self) -> Option<tokio::time::Instant> {
        self.progress.last()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::time::Instant;
    use tokio_tungstenite::MaybeTlsStream;

    #[tokio::test(start_paused = true)]
    async fn a_message_that_trickles_in_is_progress_and_a_ping_is_not() {
        let (client, server) = tokio::io::duplex(1024);
        let (client, progress) = Watched::new(client);
        let (client, server) = tokio::join!(
            tokio_tungstenite::client_async("ws://localhost/", MaybeTlsStream::Plain(client)),
            tokio_tungstenite::accept_async(server),
        );
        let transport = WebSocketTransport::new(client.unwrap().0, progress);
        let mut server = server.unwrap().into_inner();

        let start = Instant::now();
        let peer = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            // An empty ping.
            server.write_all(&[0x89, 0]).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            let after_ping = transport.last_progress();
            // A binary message of three bytes, one byte at a time.
            for byte in [0x82, 3, 7, 8, 9] {
                tokio::time::sleep(Duration::from_secs(1)).await;
                server.write_all(&[byte]).await.unwrap();
            }
            after_ping
        };
        let (message, after_ping) = tokio::join!(transport.recv(), peer);
        assert_eq!(&message.unwrap()[..], [7, 8, 9]);
        assert!(after_ping.is_none_or(|at| at <= start), "{after_ping:?}");
        let last = transport.last_progress().expect("the message took a while");
        // The fifth byte completes the message.
        assert_eq!(last.duration_since(start).as_secs(), 14);
    }
}
