/// Lancache detection and URL rewriting for local CDN caches.
pub mod lancache;
/// Lock-free CDN server pool with health tracking and round-robin selection.
pub mod pool;
/// CDN server address representation.
pub mod server;

pub use self::pool::CdnServerPool;
pub use self::server::CdnServer;
use crate::depot::ChunkId;
use crate::depot::DepotId;
use crate::depot::ManifestId;
use crate::error::Error;
use bytes::Bytes;
use std::time::Duration;

/// How long a CDN server may be silent. There is no limit on a whole
/// download: a slow one goes on for as long as data keeps coming.
#[derive(Clone, Copy, Debug)]
pub struct CdnTimeouts {
    /// Opening the connection.
    pub connect: Duration,
    /// From the request to the response headers, including the connection,
    /// and between two pieces of the body.
    pub read: Duration,
}

impl Default for CdnTimeouts {
    /// `read` is the `RequestTimeout` of SteamKit's CDN client, which covers
    /// the same time up to the headers. SteamKit then gives the whole body 60
    /// seconds; here every pause in it gets the 10 seconds instead, so a
    /// large manifest on a slow line is not cut. `connect` is SteamKit's
    /// default `ConnectionTimeout`.
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(5),
            read: Duration::from_secs(10),
        }
    }
}

/// HTTP client for downloading manifests and chunks from Steam's CDN.
/// Validates response status codes and parses `Retry-After` headers.
/// Supports lancache proxying via [`with_lancache`](Self::with_lancache).
pub struct CdnClient {
    client: reqwest::Client,
    lancache_ip: Option<std::net::IpAddr>,
}

impl CdnClient {
    pub fn new() -> Result<Self, Error> {
        Self::with_timeouts(CdnTimeouts::default())
    }

    pub fn with_timeouts(timeouts: CdnTimeouts) -> Result<Self, Error> {
        crate::tls::ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .connect_timeout(timeouts.connect)
            .read_timeout(timeouts.read)
            .build()
            .map_err(Error::Http)?;
        Ok(Self {
            client,
            lancache_ip: None,
        })
    }

    pub fn with_lancache(mut self) -> Self {
        self.lancache_ip = lancache::detect();
        self
    }

    pub fn is_lancache(&self) -> bool {
        self.lancache_ip.is_some()
    }

    pub async fn download_manifest(
        &self,
        server: &CdnServer,
        depot_id: DepotId,
        manifest_id: ManifestId,
        request_code: u64,
        cdn_auth_token: Option<&str>,
    ) -> Result<Bytes, Error> {
        let path = format!(
            "/depot/{}/manifest/{}/5/{}",
            depot_id.0, manifest_id.0, request_code
        );
        let url = self.build_url(server, &path, cdn_auth_token);
        self.fetch(server, &url).await
    }

    pub async fn download_chunk(
        &self,
        server: &CdnServer,
        depot_id: DepotId,
        chunk_id: &ChunkId,
        cdn_auth_token: Option<&str>,
    ) -> Result<Bytes, Error> {
        let path = format!("/depot/{}/chunk/{}", depot_id.0, chunk_id);
        let url = self.build_url(server, &path, cdn_auth_token);
        self.fetch(server, &url).await
    }

    async fn fetch(&self, server: &CdnServer, url: &str) -> Result<Bytes, Error> {
        let response = async {
            let resp = self.build_request(server, url).send().await?;
            Self::check_response(resp).await
        };
        response.await.map_err(|e| match e {
            Error::Http(e) if e.is_timeout() => Error::CdnTimeout {
                host: server.host.clone(),
            },
            // The URL carries the CDN auth token, and errors get logged.
            Error::Http(e) => Error::Http(e.without_url()),
            e => e,
        })
    }

    /// Download a manifest with CDN pool rotation and fallback. Picks a server
    /// from `pool` and, on a transport or CDN error, cools that server down and
    /// retries with the next healthy one. Tries each server at most once and
    /// returns the last error if every server fails.
    ///
    /// Prefer this over [`download_manifest`](Self::download_manifest) whenever a
    /// [`CdnServerPool`] is available: Steam's directory lists internal hosts
    /// (e.g. `*.valve.org`, reporting load 0 so they sort first) that do not
    /// resolve publicly, so a single-server fetch deterministically hits an
    /// unreachable host.
    pub async fn download_manifest_pooled(
        &self,
        pool: &CdnServerPool,
        depot_id: DepotId,
        manifest_id: ManifestId,
        request_code: u64,
        cdn_auth_token: Option<&str>,
    ) -> Result<Bytes, Error> {
        let mut last_err = None;
        for _ in 0..pool.len() {
            let (server, wait) = pool.pick();
            if !wait.is_zero() {
                tracing::warn!(
                    server = %server.host,
                    wait_secs = wait.as_secs_f32(),
                    "all CDN servers in cooldown, waiting"
                );
                tokio::time::sleep(wait).await;
            }
            match self
                .download_manifest(server, depot_id, manifest_id, request_code, cdn_auth_token)
                .await
            {
                Ok(data) => {
                    pool.report_success(server);
                    return Ok(data);
                }
                Err(e) => {
                    let retry_after = match &e {
                        Error::CdnStatus { retry_after, .. } => *retry_after,
                        _ => None,
                    }
                    .map(std::time::Duration::from_secs);
                    tracing::warn!(
                        server = %server.host,
                        error = %e,
                        "manifest download failed, trying another CDN server"
                    );
                    pool.report_failure(server, retry_after);
                    last_err = Some(e);
                }
            }
        }
        // `CdnServerPool::new` asserts the pool is non-empty, so the loop runs at
        // least once and `last_err` is always set when we reach this point.
        match last_err {
            Some(e) => Err(e),
            None => unreachable!("CdnServerPool is non-empty by construction"),
        }
    }

    async fn check_response(resp: reqwest::Response) -> Result<Bytes, Error> {
        let status = resp.status();
        if status == reqwest::StatusCode::OK {
            return Ok(resp.bytes().await?);
        }
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        Err(Error::CdnStatus {
            status,
            retry_after,
        })
    }

    fn build_url(&self, server: &CdnServer, path: &str, cdn_auth_token: Option<&str>) -> String {
        if let Some(ip) = self.lancache_ip {
            lancache::build_url(ip, server, path)
        } else {
            server.build_url(path, cdn_auth_token)
        }
    }

    fn build_request(&self, server: &CdnServer, url: &str) -> reqwest::RequestBuilder {
        let mut req = self.client.get(url);
        if self.lancache_ip.is_some() {
            req = req.header("Host", lancache::host_header(server));
        }
        req
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdn::pool::CdnServerPool;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    /// Long enough for a busy CI machine to get a write through in time.
    const READ_TIMEOUT: Duration = Duration::from_secs(1);

    fn impatient_client() -> CdnClient {
        CdnClient::with_timeouts(CdnTimeouts {
            connect: Duration::from_secs(5),
            read: READ_TIMEOUT,
        })
        .unwrap()
    }

    /// A server that takes the connection and never answers. The system
    /// accepts connections for a listener by itself.
    async fn silent_server() -> (TcpListener, CdnServer) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, CdnServer::http("127.0.0.1", port))
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let (_listener, silent) = silent_server().await;
        let err = impatient_client()
            .download_chunk(&silent, DepotId(1), &ChunkId([0; 20]), Some("?token=x"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::CdnTimeout { host } if host == "127.0.0.1"),
            "{err:?}"
        );
    }

    /// The timeout is per read, so a body that takes three times as long
    /// arrives whole.
    #[tokio::test]
    async fn a_slow_but_steady_server_is_not_cut_off() {
        const PIECES: usize = 15;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {PIECES}\r\n\r\n");
            sock.write_all(head.as_bytes()).await.unwrap();
            for _ in 0..PIECES {
                tokio::time::sleep(READ_TIMEOUT / 5).await;
                sock.write_all(b"x").await.unwrap();
            }
        });

        let start = std::time::Instant::now();
        let body = impatient_client()
            .download_manifest(
                &CdnServer::http("127.0.0.1", port),
                DepotId(1),
                ManifestId(2),
                3,
                None,
            )
            .await
            .expect("data kept coming");
        assert_eq!(body.len(), PIECES);
        assert!(start.elapsed() > READ_TIMEOUT * 2);
    }

    /// Regression: Steam's directory lists internal hosts (e.g. `*.valve.org`,
    /// load=0) that sort first but do not resolve, so the pooled download must
    /// skip a failing server and fall back to a healthy one.
    #[tokio::test]
    async fn download_manifest_pooled_falls_back_past_failing_server() {
        let body = b"decompressed-manifest-bytes".to_vec();

        // Healthy server: a minimal HTTP/1.1 responder that returns 200.
        let good = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good_port = good.local_addr().unwrap().port();
        let resp_body = body.clone();
        tokio::spawn(async move {
            let (mut sock, _) = good.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await.unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                resp_body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(&resp_body).await.unwrap();
            sock.flush().await.unwrap();
        });

        // Dead server: bind then drop so the port refuses connections.
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);

        // Dead server first, mirroring the load=0 internal host that sorts first.
        let pool = CdnServerPool::new(vec![
            CdnServer::http("127.0.0.1", dead_port),
            CdnServer::http("127.0.0.1", good_port),
        ]);

        let cdn = CdnClient::new().unwrap();
        let data = cdn
            .download_manifest_pooled(&pool, DepotId(700331), ManifestId(123), 5, None)
            .await
            .expect("should fall back to the healthy server");
        assert_eq!(data.as_ref(), body.as_slice());
    }
}
