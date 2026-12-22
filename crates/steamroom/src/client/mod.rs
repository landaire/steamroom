mod answer;
/// Client message construction and header encoding.
pub mod msg;
/// Multi-message unpacking (gzip-compressed message batches).
pub mod multi;
mod session;

pub use self::session::SessionEnd;

pub(crate) use self::answer::CALL_TIMEOUT;
use self::answer::Echo;
use self::answer::Expected;
use self::msg::ClientMsg;
use self::session::Session;
use crate::apps::AccessToken;
use crate::apps::AppInfo;
use crate::apps::BranchPasswordHash;
use crate::apps::PackageInfo;
use crate::apps::UnlockedBranch;
use crate::auth::AuthClientId;
use crate::auth::AuthSession;
use crate::auth::AuthTokens;
use crate::auth::GuardType;
use crate::auth::PollInterval;
use crate::auth::QrAuthSession;
use crate::cdn::CdnServer;
use crate::content::CdnAuthToken;
use crate::depot::AppId;
use crate::depot::CellId;
use crate::depot::DepotId;
use crate::depot::DepotKey;
use crate::depot::ManifestId;
use crate::depot::PackageId;
use crate::error::ConnectionError;
use crate::error::Error;
use crate::generated;
use crate::messages::header;
use crate::messages::header::PacketHeader;
use crate::types::SteamId;
use crate::types::key_value::KeyValue;

use crate::messages::EMsg;
use crate::messages::RawEMsg;
use crate::transport::Transport;
use bytes::Bytes;
use prost::Message;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tracing::debug;
use tracing::trace;

pub const PROTOCOL_VERSION: u32 = 65581;

/// The connection and the identifiers every message on it carries.
struct Link {
    transport: Box<dyn Transport>,
    cipher: OnceLock<crate::connection::encryption::SessionCipher>,
    steam_id: AtomicU64,
    session_id: AtomicI32,
    logged_in: AtomicBool,
}

struct ClientInner {
    link: Arc<Link>,
    source_job_id: AtomicU64,
    answered_calls: AtomicU64,
    /// The rest of a `MULTI` read by a call on a replayed connection, which
    /// has no session task.
    unread: Mutex<VecDeque<IncomingMsg>>,
    /// The reader of a live connection, started by the hello. Dropped with
    /// the last clone of the client, which stops its task.
    session: OnceLock<Session>,
}

pub struct SteamClient<S: Clone> {
    inner: Arc<ClientInner>,
    _state: S,
}

impl<S: Clone> Clone for SteamClient<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            _state: self._state.clone(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Disconnected;
#[derive(Clone, Copy)]
pub struct Connected;
#[derive(Clone, Copy)]
pub struct Encrypted;
#[derive(Clone, Copy)]
pub struct Ready;
#[derive(Clone, Copy)]
pub struct LoggedIn;

pub type DisconnectedClient = SteamClient<Disconnected>;

#[derive(Clone, Debug)]
pub struct IncomingMsg {
    pub emsg: EMsg,
    pub is_protobuf: bool,
    pub header: generated::CMsgProtoBufHeader,
    pub body: Bytes,
}

pub struct ServiceResponse {
    pub body: Bytes,
}

impl ServiceResponse {
    pub fn decode<M: Message + Default>(&self) -> Result<M, prost::DecodeError> {
        M::decode(&*self.body)
    }
}

impl SteamClient<Disconnected> {
    pub async fn connect<T: Transport>(
        transport: T,
    ) -> Result<(SteamClient<Connected>, async_channel::Receiver<IncomingMsg>), Error> {
        let (_tx, rx) = async_channel::unbounded();
        let inner = Arc::new(ClientInner::new(transport));

        Ok((
            SteamClient {
                inner,
                _state: Connected,
            },
            rx,
        ))
    }

    /// Connect via WebSocket — skips encryption handshake (TLS handles it).
    /// Messages are sent/received as plaintext over the WebSocket.
    pub async fn connect_ws<T: Transport>(
        transport: T,
    ) -> Result<(SteamClient<Encrypted>, async_channel::Receiver<IncomingMsg>), Error> {
        let (_tx, rx) = async_channel::unbounded();
        let inner = Arc::new(ClientInner::new(transport));

        Ok((
            SteamClient {
                inner,
                _state: Encrypted,
            },
            rx,
        ))
    }
}

impl SteamClient<Connected> {
    pub async fn encrypt(self) -> Result<SteamClient<Encrypted>, Error> {
        debug!("waiting for ChannelEncryptRequest...");
        let link = &self.inner.link;
        // Wait for ChannelEncryptRequest
        let data = link.in_time(link.transport.recv()).await?;
        debug!("received {} bytes", data.len());
        let parsed = header::PacketHeader::parse(&data)?;
        let (emsg, body) = match parsed {
            PacketHeader::Simple { header, body } => (header.emsg, body),
            _ => return Err(ConnectionError::EncryptionFailed.into()),
        };

        if emsg != EMsg::CHANNEL_ENCRYPT_REQUEST {
            return Err(ConnectionError::UnexpectedEMsg {
                expected: EMsg::CHANNEL_ENCRYPT_REQUEST,
                got: emsg,
            }
            .into());
        }

        // Generate session key
        let mut session_key = [0u8; 32];
        getrandom::fill(&mut session_key).expect("RNG failed");

        // The body contains: protocol version (u32) + universe (u32) + optional nonce (16 bytes)
        // We need to encrypt (session_key + nonce) with Steam's RSA public key
        let nonce = if body.len() > 8 {
            &body[8..]
        } else {
            &[] as &[u8]
        };

        let mut plaintext = Vec::with_capacity(32 + nonce.len());
        plaintext.extend_from_slice(&session_key);
        plaintext.extend_from_slice(nonce);
        let encrypted_key = crate::crypto::rsa::encrypt_with_steam_public_key(&plaintext)?;

        // Build ChannelEncryptResponse
        // Layout: protocol_version(u32) + key_size(u32) + encrypted_key + crc32 + trailing_zeros(u32)
        let mut response_body = Vec::new();
        response_body.extend_from_slice(&1u32.to_le_bytes()); // protocol version
        response_body.extend_from_slice(&(encrypted_key.len() as u32).to_le_bytes());
        response_body.extend_from_slice(&encrypted_key);
        let crc = crc32fast::hash(&encrypted_key);
        response_body.extend_from_slice(&crc.to_le_bytes());
        response_body.extend_from_slice(&0u32.to_le_bytes());

        // Send as simple (non-protobuf) message
        let mut packet = Vec::new();
        let raw = RawEMsg::without_proto(EMsg::CHANNEL_ENCRYPT_RESPONSE);
        packet.extend_from_slice(&raw.0.to_le_bytes());
        packet.extend_from_slice(&u64::MAX.to_le_bytes()); // target_job_id
        packet.extend_from_slice(&u64::MAX.to_le_bytes()); // source_job_id
        packet.extend_from_slice(&response_body);

        debug!(
            "encrypt response packet ({} bytes): {:02x?}",
            packet.len(),
            &packet[..std::cmp::min(64, packet.len())]
        );
        link.in_time(link.transport.send(&packet)).await?;

        // Wait for ChannelEncryptResult
        let data = link.in_time(link.transport.recv()).await?;
        let parsed = header::PacketHeader::parse(&data)?;
        let (emsg, body) = match parsed {
            PacketHeader::Simple { header, body } => (header.emsg, body),
            _ => return Err(ConnectionError::EncryptionFailed.into()),
        };

        if emsg != EMsg::CHANNEL_ENCRYPT_RESULT {
            return Err(ConnectionError::UnexpectedEMsg {
                expected: EMsg::CHANNEL_ENCRYPT_RESULT,
                got: emsg,
            }
            .into());
        }

        if body.len() >= 4 {
            let code = u32::from_le_bytes(body[..4].try_into().unwrap()) as i32;
            debug!("ChannelEncryptResult code={code}");
            crate::enums::eresult(code).map_err(|_| ConnectionError::EncryptionFailed)?;
        }

        // Store the session cipher
        let cipher = crate::connection::encryption::SessionCipher::new(session_key);
        let _ = link.cipher.set(cipher);

        debug!("encryption handshake complete");
        Ok(SteamClient {
            inner: self.inner,
            _state: Encrypted,
        })
    }
}

impl Link {
    /// The runtime to wait on for Steam. None on a replayed connection, which
    /// nobody can leave waiting. Timers and tasks panic outside a runtime.
    fn runtime(&self) -> Result<Option<tokio::runtime::Handle>, Error> {
        if !self.transport.is_live() {
            return Ok(None);
        }
        let handle = tokio::runtime::Handle::try_current();
        Ok(Some(handle.map_err(|_| ConnectionError::NoRuntime)?))
    }

    /// Give up on a step of the handshake that takes too long.
    async fn in_time<T>(&self, step: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        match self.runtime()? {
            Some(_) => tokio::time::timeout(CALL_TIMEOUT, step)
                .await
                .map_err(|_| ConnectionError::NoAnswer)?,
            None => step.await,
        }
    }

    fn is_logged_in(&self) -> bool {
        self.logged_in.load(Ordering::Relaxed)
    }

    /// Take over what a successful logon response says about the session.
    fn logged_on(&self, msg: &IncomingMsg) -> Option<generated::CMsgClientLogonResponse> {
        let resp = generated::CMsgClientLogonResponse::decode_checked(&msg.body).ok()?;
        if let Some(steam_id) = msg.header.steamid {
            self.steam_id.store(steam_id, Ordering::Relaxed);
        }
        if let Some(session_id) = msg.header.client_sessionid {
            self.session_id.store(session_id, Ordering::Relaxed);
        }
        self.logged_in.store(true, Ordering::Relaxed);
        debug!(
            "logged in, steamid={}",
            self.steam_id.load(Ordering::Relaxed)
        );
        Some(resp)
    }

    async fn send(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        let data = msg.to_bytes();
        if let Some(cipher) = self.cipher.get() {
            let encrypted = cipher.encrypt(&data);
            self.transport.send(&encrypted).await
        } else {
            self.transport.send(&data).await
        }
    }

    /// Receive one decrypted packet. Its messages come from [`unpack`].
    async fn recv(&self) -> Result<Bytes, Error> {
        let raw = self.transport.recv().await?;
        match self.cipher.get() {
            Some(cipher) => Ok(cipher
                .decrypt(&raw)
                .map_err(|_| ConnectionError::EncryptionFailed)?
                .into()),
            None => Ok(raw),
        }
    }

    /// A message carrying the logged-in session's identifiers.
    fn message<'a>(&self, emsg: EMsg, body: &'a [u8]) -> ClientMsg<'a> {
        let mut msg = ClientMsg::with_body(emsg, body);
        msg.header.steamid = Some(self.steam_id.load(Ordering::Relaxed));
        msg.header.client_sessionid = Some(self.session_id.load(Ordering::Relaxed));
        msg
    }
}

impl ClientInner {
    fn new(transport: impl Transport) -> Self {
        Self {
            link: Arc::new(Link {
                transport: Box::new(transport),
                cipher: OnceLock::new(),
                steam_id: AtomicU64::new(0),
                session_id: AtomicI32::new(0),
                logged_in: AtomicBool::new(false),
            }),
            source_job_id: AtomicU64::new(1),
            answered_calls: AtomicU64::new(0),
            unread: Mutex::new(VecDeque::new()),
            session: OnceLock::new(),
        }
    }

    fn unread(&self) -> MutexGuard<'_, VecDeque<IncomingMsg>> {
        self.unread.lock().expect("no code panics under this lock")
    }

    async fn send(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        match self.session.get() {
            Some(session) => session.send(msg).await,
            None => self.link.send(msg).await,
        }
    }

    async fn recv(&self) -> Result<IncomingMsg, Error> {
        if let Some(session) = self.session.get() {
            return session.recv().await;
        }
        loop {
            if let Some(msg) = self.unread().pop_front() {
                return Ok(msg);
            }
            let packet = self.link.recv().await?;
            let messages = unpack(&packet)?.collect::<Result<Vec<_>, _>>()?;
            self.unread().extend(messages);
        }
    }

    /// Send `msg` as a job and wait for its answer, a message of the kind
    /// `answer`.
    async fn request(
        &self,
        mut msg: ClientMsg<'_>,
        answer: EMsg,
        echo: Echo,
    ) -> Result<IncomingMsg, Error> {
        let job_id = self.source_job_id.fetch_add(1, Ordering::Relaxed);
        msg.header.jobid_source = Some(job_id);
        let expected = Expected {
            emsg: answer,
            job_id: Some(job_id),
            echo,
        };
        self.exchange(&msg, expected).await
    }

    async fn exchange(
        &self,
        msg: &ClientMsg<'_>,
        expected: Expected,
    ) -> Result<IncomingMsg, Error> {
        let incoming = match self.session.get() {
            Some(session) => session.exchange(msg, expected).await?,
            None => {
                self.link.send(msg).await?;
                loop {
                    let incoming = self.recv().await?;
                    if expected.matches(&incoming, false) {
                        break incoming;
                    }
                    trace!("ignoring {:?} while waiting for an answer", incoming.emsg);
                }
            }
        };
        self.answered_calls.fetch_add(1, Ordering::Relaxed);
        if incoming.emsg == EMsg::DEST_JOB_FAILED {
            return Err(ConnectionError::RequestFailed.into());
        }
        Ok(incoming)
    }

    async fn call_service_method(
        &self,
        mut msg: ClientMsg<'_>,
        method_name: &str,
    ) -> Result<ServiceResponse, Error> {
        msg.header.target_job_name = Some(method_name.to_string());
        let incoming = self
            .request(msg, EMsg::SERVICE_METHOD_RESPONSE, Echo::AlwaysNamesJob)
            .await?;
        check_service_eresult(&incoming)?;
        Ok(ServiceResponse {
            body: incoming.body,
        })
    }

    async fn send_hello(&self) -> Result<(), Error> {
        let hello = generated::CMsgClientHello {
            protocol_version: Some(PROTOCOL_VERSION),
        };
        let body = hello.encode_to_vec();
        let msg = ClientMsg::with_body(EMsg::CLIENT_HELLO, &body);
        self.send(&msg).await
    }
}

impl SteamClient<Encrypted> {
    /// Send `CMsgClientHello` and transition to [`Ready`].
    ///
    /// Steam requires a hello message before any service-method call. Calling
    /// `prepare` is the only thing you can do in the `Encrypted` state.
    ///
    /// This also starts the background task that reads the connection from
    /// here on, so calls can run at the same time. It needs the tokio runtime
    /// this is called on to keep running, and stops when the last clone of
    /// the client is dropped. A transport that is not
    /// [live](Transport::is_live) gets no task.
    pub async fn prepare(self) -> Result<SteamClient<Ready>, Error> {
        if let Some(runtime) = self.inner.link.runtime()? {
            self.inner
                .session
                .get_or_init(|| Session::start(&runtime, Arc::clone(&self.inner.link)));
        }
        self.inner.send_hello().await?;
        Ok(SteamClient {
            inner: self.inner,
            _state: Ready,
        })
    }
}

impl SteamClient<Ready> {
    /// Log on with `msg` and start the session.
    ///
    /// From then on the client's background task sends the heartbeats Steam
    /// asks for in the logon response; without them Steam drops an idle
    /// session. See [`SteamClient::closed`] for how the session ends.
    pub async fn login(
        self,
        msg: ClientMsg<'_>,
    ) -> Result<(SteamClient<LoggedIn>, IncomingMsg), Error> {
        if self.inner.link.is_logged_in() {
            return Err(ConnectionError::AlreadyLoggedIn.into());
        }
        let incoming = self
            .inner
            .exchange(
                &msg,
                Expected {
                    emsg: EMsg::CLIENT_LOG_ON_RESPONSE,
                    job_id: None,
                    echo: Echo::Nothing,
                },
            )
            .await?;
        generated::CMsgClientLogonResponse::decode_checked(&incoming.body)?;
        if self.inner.session.get().is_none() {
            // The session task does this on a live connection.
            self.inner.link.logged_on(&incoming);
        }

        Ok((
            SteamClient {
                inner: self.inner,
                _state: LoggedIn,
            },
            incoming,
        ))
    }

    pub async fn send_msg(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        self.inner.send(msg).await
    }

    /// The next message from Steam that is not the answer to a call. A
    /// `MULTI` is unpacked: its messages are returned one by one.
    pub async fn recv_msg(&self) -> Result<IncomingMsg, Error> {
        self.inner.recv().await
    }

    pub async fn call_service_method_non_authed(
        &self,
        method_name: &str,
        body: &[u8],
    ) -> Result<ServiceResponse, Error> {
        let msg = ClientMsg::with_body(EMsg::SERVICE_METHOD_CALL_FROM_CLIENT_NON_AUTHED, body);
        self.inner.call_service_method(msg, method_name).await
    }

    pub async fn get_password_rsa_public_key(
        &self,
        account_name: &str,
    ) -> Result<generated::CAuthenticationGetPasswordRsaPublicKeyResponse, Error> {
        let req = generated::CAuthenticationGetPasswordRsaPublicKeyRequest {
            account_name: Some(account_name.to_string()),
        };
        let resp = self
            .call_service_method_non_authed(
                "Authentication.GetPasswordRSAPublicKey#1",
                &req.encode_to_vec(),
            )
            .await?;
        Ok(resp.decode()?)
    }

    pub async fn begin_auth_session_via_credentials(
        &self,
        request: generated::CAuthenticationBeginAuthSessionViaCredentialsRequest,
    ) -> Result<AuthSession, Error> {
        let resp = self
            .call_service_method_non_authed(
                "Authentication.BeginAuthSessionViaCredentials#1",
                &request.encode_to_vec(),
            )
            .await?;
        let r: generated::CAuthenticationBeginAuthSessionViaCredentialsResponse = resp.decode()?;
        Ok(AuthSession {
            client_id: r.client_id.map(AuthClientId::new),
            request_id: r.request_id,
            poll_interval: r.interval.map(PollInterval::from_secs_f32),
            allowed_confirmations: r
                .allowed_confirmations
                .iter()
                .filter_map(|c| guard_type_from_proto(c.confirmation_type))
                .collect(),
            steam_id: r.steamid.map(SteamId::new),
        })
    }

    pub async fn begin_auth_session_via_qr(
        &self,
        request: generated::CAuthenticationBeginAuthSessionViaQrRequest,
    ) -> Result<QrAuthSession, Error> {
        let resp = self
            .call_service_method_non_authed(
                "Authentication.BeginAuthSessionViaQR#1",
                &request.encode_to_vec(),
            )
            .await?;
        let r: generated::CAuthenticationBeginAuthSessionViaQrResponse = resp.decode()?;
        Ok(QrAuthSession {
            client_id: r.client_id.map(AuthClientId::new),
            request_id: r.request_id,
            challenge_url: r.challenge_url,
            poll_interval: r.interval.map(PollInterval::from_secs_f32),
            allowed_confirmations: r
                .allowed_confirmations
                .iter()
                .filter_map(|c| guard_type_from_proto(c.confirmation_type))
                .collect(),
        })
    }

    pub async fn poll_auth_session(
        &self,
        client_id: AuthClientId,
        request_id: &[u8],
    ) -> Result<Option<AuthTokens>, Error> {
        let req = generated::CAuthenticationPollAuthSessionStatusRequest {
            client_id: Some(client_id.raw()),
            request_id: Some(request_id.to_vec()),
            ..Default::default()
        };
        let resp = self
            .call_service_method_non_authed(
                "Authentication.PollAuthSessionStatus#1",
                &req.encode_to_vec(),
            )
            .await?;
        let r: generated::CAuthenticationPollAuthSessionStatusResponse = resp.decode()?;
        if let (Some(access), Some(refresh)) = (r.access_token.as_ref(), r.refresh_token.as_ref())
            && !access.is_empty()
        {
            return Ok(Some(AuthTokens {
                access_token: access.clone(),
                refresh_token: refresh.clone(),
                account_name: r.account_name,
            }));
        }
        Ok(None)
    }

    pub async fn submit_steam_guard_code(
        &self,
        client_id: AuthClientId,
        steam_id: SteamId,
        code: &str,
        code_type: GuardType,
    ) -> Result<(), Error> {
        let req = generated::CAuthenticationUpdateAuthSessionWithSteamGuardCodeRequest {
            client_id: Some(client_id.raw()),
            steamid: Some(steam_id.raw()),
            code: Some(code.to_string()),
            code_type: Some(code_type.to_proto()),
        };
        self.call_service_method_non_authed(
            "Authentication.UpdateAuthSessionWithSteamGuardCode#1",
            &req.encode_to_vec(),
        )
        .await?;
        Ok(())
    }
}

impl SteamClient<LoggedIn> {
    fn make_msg<'a>(&self, emsg: EMsg, body: &'a [u8]) -> ClientMsg<'a> {
        self.inner.link.message(emsg, body)
    }

    /// Wait until the session is over: the connection was lost, Steam
    /// logged it off, or a call got no answer for 10 seconds in which no
    /// part of a large message came in either. The session is watched all
    /// the time, so this also returns for a client that makes no calls.
    /// Every call on the client fails with [`ConnectionError::SessionEnded`]
    /// from then on.
    ///
    /// Never returns on a transport that is not
    /// [live](Transport::is_live).
    pub async fn closed(&self) -> SessionEnd {
        match self.inner.session.get() {
            Some(session) => session.ended().await,
            None => std::future::pending().await,
        }
    }

    /// Why the session is over, or `None` while it is up.
    pub fn session_end(&self) -> Option<SessionEnd> {
        self.inner.session.get().and_then(Session::end)
    }

    /// How many calls on this client and its clones Steam has answered,
    /// with a success or an error. Unchanged across a piece of work that
    /// failed with [`ConnectionError::SessionEnded`], it means the work got
    /// nothing from Steam and can be repeated on a new session.
    pub fn answered_calls(&self) -> u64 {
        self.inner.answered_calls.load(Ordering::Relaxed)
    }

    pub async fn send_msg(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        self.inner.send(msg).await
    }

    /// The next message from Steam that is not the answer to a call. A
    /// `MULTI` is unpacked: its messages are returned one by one. The 256
    /// newest messages are kept for this until it is called.
    pub async fn recv_msg(&self) -> Result<IncomingMsg, Error> {
        self.inner.recv().await
    }

    /// Send a heartbeat now. The session sends its own at the interval
    /// Steam asks for, so nothing needs to call this to stay logged in.
    pub async fn send_heartbeat(&self) -> Result<(), Error> {
        let msg = self.make_msg(EMsg::CLIENT_HEART_BEAT, &[]);
        self.inner.send(&msg).await
    }

    pub async fn call_service_method(
        &self,
        method_name: &str,
        body: &[u8],
    ) -> Result<ServiceResponse, Error> {
        let msg = self.make_msg(EMsg::SERVICE_METHOD_CALL_FROM_CLIENT, body);
        self.inner.call_service_method(msg, method_name).await
    }

    pub async fn pics_get_access_tokens(
        &self,
        app_ids: &[AppId],
    ) -> Result<Vec<AccessToken>, Error> {
        let req = generated::CMsgClientPicsAccessTokenRequest {
            appids: app_ids.iter().map(|a| a.0).collect(),
            ..Default::default()
        };
        let body = req.encode_to_vec();
        let msg = self.make_msg(EMsg::CLIENT_PICS_ACCESS_TOKEN_REQUEST, &body); // k_EMsgClientPICSAccessTokenRequest
        let incoming = self
            .inner
            .request(
                msg,
                EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE,
                Echo::Apps(app_ids.to_vec()),
            )
            .await?;
        let resp = generated::CMsgClientPicsAccessTokenResponse::decode(&*incoming.body)?;
        Ok(resp
            .app_access_tokens
            .iter()
            .map(|t| AccessToken {
                app_id: AppId(t.appid.unwrap_or(0)), // appid echoed back from our request
                token: t.access_token.unwrap_or(0),  // 0 = no token needed (free app)
            })
            .collect())
    }

    pub async fn pics_get_product_info(&self, apps: &[AccessToken]) -> Result<Vec<AppInfo>, Error> {
        let req = generated::CMsgClientPicsProductInfoRequest {
            apps: apps
                .iter()
                .map(
                    |a| generated::c_msg_client_pics_product_info_request::AppInfo {
                        appid: Some(a.app_id.0),
                        access_token: Some(a.token),
                        ..Default::default()
                    },
                )
                .collect(),
            meta_data_only: Some(false),
            ..Default::default()
        };
        let body = req.encode_to_vec();
        let msg = self.make_msg(EMsg::CLIENT_PICS_PRODUCT_INFO_REQUEST, &body); // k_EMsgClientPICSProductInfoRequest
        let incoming = self
            .inner
            .request(
                msg,
                EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE,
                Echo::Apps(apps.iter().map(|a| a.app_id).collect()),
            )
            .await?;
        let resp = generated::CMsgClientPicsProductInfoResponse::decode(&*incoming.body)?;
        Ok(resp
            .apps
            .into_iter()
            .map(|a| AppInfo {
                app_id: a.appid.map(AppId),
                change_number: a.change_number,
                kv_data: a.buffer,
            })
            .collect())
    }

    /// Fetch an app's PICS product info and decode it into a [`KeyValue`]
    /// tree. Wraps the access-token + product-info round trip.
    ///
    /// [`KeyValue`]: crate::types::key_value::KeyValue
    pub async fn app_key_values(
        &self,
        app_id: AppId,
    ) -> Result<crate::types::key_value::KeyValue, Error> {
        let token = self.app_access_token(app_id).await?;
        self.product_key_values(token).await
    }

    /// Fetch an app's PICS product info and decode it into a typed
    /// [`AppDetails`](crate::apps::AppDetails) (name, type, depots, branches).
    pub async fn app_details(&self, app_id: AppId) -> Result<crate::apps::AppDetails, Error> {
        self.app_details_with_branches(app_id, &[]).await
    }

    /// Like [`app_details`](Self::app_details), with the depot sections of
    /// password-protected `branches` merged in.
    pub async fn app_details_with_branches(
        &self,
        app_id: AppId,
        branches: &[UnlockedBranch],
    ) -> Result<crate::apps::AppDetails, Error> {
        let token = self.app_access_token(app_id).await?;
        let kv = self.product_key_values(token.clone()).await?;
        let mut details = crate::apps::AppDetails::from_key_values(app_id, kv);

        for branch in branches {
            let section = self.private_depots(&token, branch).await?;
            details = details.with_private_depots(section);
        }

        Ok(details)
    }

    /// The PICS access token for `app_id`, needed by [`private_depots`](Self::private_depots).
    pub async fn app_access_token(&self, app_id: AppId) -> Result<AccessToken, Error> {
        let tokens = self.pics_get_access_tokens(&[app_id]).await?;

        // A missing access token means the app is free / needs no token.
        Ok(tokens
            .into_iter()
            .next()
            .unwrap_or(AccessToken { app_id, token: 0 }))
    }

    async fn product_key_values(&self, token: AccessToken) -> Result<KeyValue, Error> {
        let infos = self.pics_get_product_info(&[token]).await?;
        let info = infos
            .into_iter()
            .next()
            .ok_or(crate::apps::KvDecodeError::Missing)?;

        Ok(info.key_values()?)
    }

    pub async fn pics_get_package_access_tokens(
        &self,
        package_ids: &[PackageId],
    ) -> Result<Vec<(PackageId, u64)>, Error> {
        let req = generated::CMsgClientPicsAccessTokenRequest {
            packageids: package_ids.iter().map(|p| p.0).collect(),
            ..Default::default()
        };
        let body = req.encode_to_vec();
        let msg = self.make_msg(EMsg::CLIENT_PICS_ACCESS_TOKEN_REQUEST, &body);
        let incoming = self
            .inner
            .request(
                msg,
                EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE,
                Echo::Packages(package_ids.to_vec()),
            )
            .await?;
        let resp = generated::CMsgClientPicsAccessTokenResponse::decode(&*incoming.body)?;
        Ok(resp
            .package_access_tokens
            .iter()
            .map(|t| {
                (
                    PackageId(t.packageid.unwrap_or(0)),
                    t.access_token.unwrap_or(0),
                )
            })
            .collect())
    }

    pub async fn pics_get_package_info(
        &self,
        package_ids: &[PackageId],
    ) -> Result<Vec<PackageInfo>, Error> {
        let req = generated::CMsgClientPicsProductInfoRequest {
            packages: package_ids
                .iter()
                .map(
                    |p| generated::c_msg_client_pics_product_info_request::PackageInfo {
                        packageid: Some(p.0),
                        access_token: Some(0),
                    },
                )
                .collect(),
            meta_data_only: Some(false),
            ..Default::default()
        };
        let body = req.encode_to_vec();
        let msg = self.make_msg(EMsg::CLIENT_PICS_PRODUCT_INFO_REQUEST, &body);
        let incoming = self
            .inner
            .request(
                msg,
                EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE,
                Echo::Packages(package_ids.to_vec()),
            )
            .await?;
        let resp = generated::CMsgClientPicsProductInfoResponse::decode(&*incoming.body)?;
        debug!(
            "package response: {} packages, unknown: {:?}",
            resp.packages.len(),
            resp.unknown_packageids
        );
        Ok(resp
            .packages
            .into_iter()
            .map(|p| PackageInfo {
                package_id: p.packageid.map(PackageId),
                change_number: p.change_number,
                kv_data: p.buffer,
            })
            .collect())
    }

    pub async fn get_depot_decryption_key(
        &self,
        depot_id: DepotId,
        app_id: AppId,
    ) -> Result<DepotKey, Error> {
        let req = generated::CMsgClientGetDepotDecryptionKey {
            depot_id: Some(depot_id.0),
            app_id: Some(app_id.0),
        };
        let body = req.encode_to_vec();
        let msg = self.make_msg(EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY, &body); // k_EMsgClientGetDepotDecryptionKey
        let incoming = self
            .inner
            .request(
                msg,
                EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY_RESPONSE,
                Echo::Depot(depot_id),
            )
            .await?;
        Self::parse_depot_key_response(&incoming.body)
    }

    fn parse_depot_key_response(body: &[u8]) -> Result<DepotKey, Error> {
        let resp = generated::CMsgClientGetDepotDecryptionKeyResponse::decode_checked(body)?;
        let key_data = resp
            .depot_encryption_key
            .ok_or(ConnectionError::MissingField("depot_encryption_key"))?;
        if key_data.len() != 32 {
            return Err(ConnectionError::EncryptionFailed.into());
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&key_data);
        Ok(DepotKey(key))
    }

    /// Exchange a branch password for the branches it unlocks. One password
    /// can unlock several branches.
    pub async fn check_app_beta_password(
        &self,
        app_id: AppId,
        password: &str,
    ) -> Result<Vec<UnlockedBranch>, Error> {
        let req = generated::CMsgClientCheckAppBetaPassword {
            app_id: Some(app_id.0),
            betapassword: Some(password.to_string()),
            language: None,
        };
        let body = req.encode_to_vec();
        let msg = self.make_msg(EMsg::CLIENT_CHECK_APP_BETA_PASSWORD, &body);
        let incoming = self
            .inner
            .request(
                msg,
                EMsg::CLIENT_CHECK_APP_BETA_PASSWORD_RESPONSE,
                Echo::Nothing,
            )
            .await?;
        Self::parse_beta_password_response(app_id, &incoming.body)
    }

    fn parse_beta_password_response(
        app_id: AppId,
        body: &[u8],
    ) -> Result<Vec<UnlockedBranch>, Error> {
        let resp = generated::CMsgClientCheckAppBetaPasswordResponse::decode(body)?;
        let code = resp
            .eresult
            .ok_or(ConnectionError::MissingField("eresult"))?;
        crate::enums::eresult(code)
            .map_err(|result| ConnectionError::BranchPasswordRejected { app_id, result })?;

        resp.betapasswords
            .into_iter()
            .map(|entry| {
                let name = entry
                    .betaname
                    .ok_or(ConnectionError::MissingField("betaname"))?;
                let hash_hex = entry
                    .betapassword
                    .ok_or(ConnectionError::MissingField("betapassword"))?;
                let hash = crate::util::hex::decode(&hash_hex)
                    .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
                    .ok_or(ConnectionError::MalformedField("betapassword"))?;

                Ok(UnlockedBranch {
                    name,
                    password_hash: BranchPasswordHash(hash),
                })
            })
            .collect()
    }

    /// Fetch the depot section of a password-protected branch. Steam omits
    /// these branches from regular product info. Merge the result with
    /// [`AppDetails::with_private_depots`](crate::apps::AppDetails::with_private_depots).
    pub async fn private_depots(
        &self,
        token: &AccessToken,
        branch: &UnlockedBranch,
    ) -> Result<KeyValue, Error> {
        let req = generated::CMsgClientPicsPrivateBetaRequest {
            appid: Some(token.app_id.0),
            access_token: Some(token.token),
            beta_name: Some(branch.name.clone()),
            password_hash: Some(branch.password_hash.0.to_vec()),
        };
        let body = req.encode_to_vec();
        let msg = self.make_msg(EMsg::CLIENT_PICS_PRIVATE_BETA_REQUEST, &body);
        let incoming = self
            .inner
            .request(msg, EMsg::CLIENT_PICS_PRIVATE_BETA_RESPONSE, Echo::Nothing)
            .await?;
        Self::parse_private_beta_response(token.app_id, branch, &incoming.body)
    }

    fn parse_private_beta_response(
        app_id: AppId,
        branch: &UnlockedBranch,
        body: &[u8],
    ) -> Result<KeyValue, Error> {
        let resp = generated::CMsgClientPicsPrivateBetaResponse::decode(body)?;
        let code = resp
            .eresult
            .ok_or(ConnectionError::MissingField("eresult"))?;
        crate::enums::eresult(code).map_err(|result| ConnectionError::PrivateBranchDenied {
            app_id,
            branch: branch.name.clone(),
            result,
        })?;
        let section = resp
            .depot_section
            .ok_or(ConnectionError::MissingField("depot_section"))?;

        Ok(crate::apps::decode_kv(&section)?)
    }

    pub async fn get_cdn_servers(
        &self,
        cell_id: CellId,
        max_servers: Option<u32>,
    ) -> Result<Vec<CdnServer>, Error> {
        let req = generated::CContentServerDirectoryGetServersForSteamPipeRequest {
            cell_id: Some(cell_id.0),
            max_servers,
            ..Default::default()
        };
        let resp = self
            .call_service_method(
                "ContentServerDirectory.GetServersForSteamPipe#1",
                &req.encode_to_vec(),
            )
            .await?;
        let r: generated::CContentServerDirectoryGetServersForSteamPipeResponse = resp.decode()?;
        Ok(r.servers
            .iter()
            .filter_map(|s| {
                let host_str = s.host.as_deref()?;
                let https = s.https_support.as_deref() == Some("mandatory")
                    || s.https_support.as_deref() == Some("optional");
                let (host, port) = if let Some((h, p)) = host_str.rsplit_once(':') {
                    (
                        h.to_string(),
                        p.parse().unwrap_or(if https { 443 } else { 80 }),
                    )
                } else {
                    (host_str.to_string(), if https { 443 } else { 80 })
                };
                Some(CdnServer {
                    host,
                    port,
                    https,
                    vhost: s.vhost.clone().unwrap_or_default(),
                })
            })
            .collect())
    }

    pub async fn get_manifest_request_code(
        &self,
        app_id: AppId,
        depot_id: DepotId,
        manifest_id: ManifestId,
        branch: Option<&str>,
        branch_password_hash: Option<&str>,
    ) -> Result<Option<u64>, Error> {
        let req = manifest_request_code_request(
            app_id,
            depot_id,
            manifest_id,
            branch,
            branch_password_hash,
        );
        let resp = self
            .call_service_method(
                "ContentServerDirectory.GetManifestRequestCode#1",
                &req.encode_to_vec(),
            )
            .await?;
        let r: generated::CContentServerDirectoryGetManifestRequestCodeResponse = resp.decode()?;
        Ok(r.manifest_request_code)
    }

    pub async fn get_cdn_auth_token(
        &self,
        app_id: AppId,
        depot_id: DepotId,
        host_name: &str,
    ) -> Result<CdnAuthToken, Error> {
        let req = generated::CContentServerDirectoryGetCdnAuthTokenRequest {
            depot_id: Some(depot_id.0),
            host_name: Some(host_name.to_string()),
            app_id: Some(app_id.0),
        };
        let resp = self
            .call_service_method(
                "ContentServerDirectory.GetCDNAuthToken#1",
                &req.encode_to_vec(),
            )
            .await?;
        let r: generated::CContentServerDirectoryGetCdnAuthTokenResponse = resp.decode()?;
        Ok(CdnAuthToken {
            token: r.token,
            expiration_time: r.expiration_time,
        })
    }
}

/// The messages in a packet: those inside a `MULTI`, or the packet itself.
fn unpack(packet: &[u8]) -> Result<impl Iterator<Item = Result<IncomingMsg, Error>>, Error> {
    let msg = parse_incoming(packet)?;
    let (single, inner) = if msg.emsg == EMsg::MULTI {
        (None, multi::unpack_multi(&msg.body)?)
    } else {
        (Some(Ok(msg)), Vec::new())
    };
    Ok(single
        .into_iter()
        .chain(inner.into_iter().map(|data| parse_incoming(&data))))
}

fn parse_incoming(data: &[u8]) -> Result<IncomingMsg, Error> {
    let parsed = header::PacketHeader::parse(data)?;
    match parsed {
        PacketHeader::Protobuf { header: h, body } => {
            let proto_header = h.decode_header().unwrap_or_default();
            Ok(IncomingMsg {
                emsg: h.emsg,
                is_protobuf: true,
                header: proto_header,
                body,
            })
        }
        PacketHeader::Simple { header: h, body } => Ok(IncomingMsg {
            emsg: h.emsg,
            is_protobuf: false,
            header: generated::CMsgProtoBufHeader {
                jobid_source: Some(h.source_job_id),
                jobid_target: Some(h.target_job_id),
                ..Default::default()
            },
            body,
        }),
        PacketHeader::Extended { header: h, body } => Ok(IncomingMsg {
            emsg: h.emsg,
            is_protobuf: false,
            header: generated::CMsgProtoBufHeader {
                steamid: Some(h.steam_id),
                client_sessionid: Some(h.session_id),
                jobid_source: Some(h.source_job_id),
                jobid_target: Some(h.target_job_id),
                ..Default::default()
            },
            body,
        }),
    }
}

fn check_service_eresult(msg: &IncomingMsg) -> Result<(), Error> {
    if let Some(code) = msg.header.eresult {
        crate::enums::eresult(code).map_err(ConnectionError::ServiceMethodFailed)?;
    }
    Ok(())
}

/// Trait for protobuf response messages that contain an `eresult` field.
/// Implement this for any response proto where the eresult must be checked.
///
/// The default [`decode_checked`](HasEResult::decode_checked) maps non-OK
/// eresults to [`ConnectionError::ServiceMethodFailed`]. Override it for
/// messages that need a more specific error (e.g. `DepotAccessDenied`).
pub trait HasEResult: prost::Message + Default {
    fn get_eresult(&self) -> Option<i32>;

    fn decode_checked(buf: &[u8]) -> Result<Self, Error> {
        let msg = Self::decode(buf)?;
        let code = msg
            .get_eresult()
            .ok_or(ConnectionError::MissingField("eresult"))?;
        crate::enums::eresult(code).map_err(ConnectionError::ServiceMethodFailed)?;
        Ok(msg)
    }
}

impl HasEResult for generated::CMsgClientLogonResponse {
    fn get_eresult(&self) -> Option<i32> {
        self.eresult
    }

    fn decode_checked(buf: &[u8]) -> Result<Self, Error> {
        let msg = Self::decode(buf)?;
        let code = msg
            .get_eresult()
            .ok_or(ConnectionError::MissingField("eresult"))?;
        crate::enums::eresult(code).map_err(ConnectionError::LogonFailed)?;
        Ok(msg)
    }
}

impl HasEResult for generated::CMsgClientGetDepotDecryptionKeyResponse {
    fn get_eresult(&self) -> Option<i32> {
        self.eresult
    }

    fn decode_checked(buf: &[u8]) -> Result<Self, Error> {
        let msg = Self::decode(buf)?;
        let code = msg
            .get_eresult()
            .ok_or(ConnectionError::MissingField("eresult"))?;
        let depot_id = msg.depot_id.unwrap_or(0);
        crate::enums::eresult(code).map_err(|_| ConnectionError::DepotAccessDenied(depot_id))?;
        Ok(msg)
    }
}

fn guard_type_from_proto(confirmation_type: Option<i32>) -> Option<GuardType> {
    // A confirmation entry with no type is meaningless and dropped; a present
    // but unrecognized type is retained as GuardType::Unknown.
    Some(GuardType::from_proto(confirmation_type?))
}

/// Build a `GetManifestRequestCode` request. The default branch is sent as no
/// branch at all (and no password), as SteamKit and the Steam client do; a
/// named beta branch is sent as given, with its password hash.
fn manifest_request_code_request(
    app_id: AppId,
    depot_id: DepotId,
    manifest_id: ManifestId,
    branch: Option<&str>,
    branch_password_hash: Option<&str>,
) -> generated::CContentServerDirectoryGetManifestRequestCodeRequest {
    let branch = branch.filter(|b| !b.eq_ignore_ascii_case("public"));
    generated::CContentServerDirectoryGetManifestRequestCodeRequest {
        app_id: Some(app_id.0),
        depot_id: Some(depot_id.0),
        manifest_id: Some(manifest_id.0),
        app_branch: branch.map(str::to_string),
        branch_password_hash: branch.and(branch_password_hash).map(str::to_string),
    }
}

#[cfg(test)]
mod manifest_request_code_tests {
    use super::*;

    fn req(
        branch: Option<&str>,
        hash: Option<&str>,
    ) -> generated::CContentServerDirectoryGetManifestRequestCodeRequest {
        manifest_request_code_request(AppId(221100), DepotId(221101), ManifestId(7), branch, hash)
    }

    #[test]
    fn public_branch_is_sent_as_no_branch() {
        for name in ["public", "Public", "PUBLIC"] {
            let r = req(Some(name), Some("hash"));
            assert_eq!(r.app_branch, None);
            assert_eq!(r.branch_password_hash, None);
        }
        assert_eq!(req(None, None).app_branch, None);
    }

    #[test]
    fn named_branch_and_password_are_kept() {
        let r = req(Some("experimental"), Some("hash"));
        assert_eq!(r.app_branch.as_deref(), Some("experimental"));
        assert_eq!(r.branch_password_hash.as_deref(), Some("hash"));
        assert_eq!(r.app_id, Some(221100));
        assert_eq!(r.depot_id, Some(221101));
        assert_eq!(r.manifest_id, Some(7));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::enums::EResultError;

    #[test]
    fn wrong_branch_password_is_a_typed_rejection() {
        // Steam answers an unknown password with k_EResultFail and no entries.
        let body = generated::CMsgClientCheckAppBetaPasswordResponse {
            eresult: Some(2),
            betapasswords: Vec::new(),
        }
        .encode_to_vec();

        let err = SteamClient::<LoggedIn>::parse_beta_password_response(AppId(107410), &body)
            .unwrap_err();
        assert!(matches!(
            err,
            Error::Connection(ConnectionError::BranchPasswordRejected {
                app_id: AppId(107410),
                result: EResultError::Fail,
            })
        ));
    }

    #[test]
    fn branch_password_response_decodes_hex_hash() {
        let hash_hex = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        let body = generated::CMsgClientCheckAppBetaPasswordResponse {
            eresult: Some(1),
            betapasswords: vec![
                generated::c_msg_client_check_app_beta_password_response::BetaPassword {
                    betaname: Some("legacy".to_owned()),
                    betapassword: Some(hash_hex.to_owned()),
                    betadescription: None,
                },
            ],
        }
        .encode_to_vec();

        let unlocked =
            SteamClient::<LoggedIn>::parse_beta_password_response(AppId(107410), &body).unwrap();
        assert_eq!(unlocked.len(), 1);
        assert_eq!(unlocked[0].name, "legacy");
        assert_eq!(
            crate::util::hex::encode(&unlocked[0].password_hash.0),
            hash_hex
        );
    }
}
