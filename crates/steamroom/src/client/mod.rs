/// Client message construction and header encoding.
pub mod msg;
/// Multi-message unpacking (gzip-compressed message batches).
pub mod multi;

use self::msg::ClientMsg;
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
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tracing::debug;
use tracing::trace;

pub const PROTOCOL_VERSION: u32 = 65581;

struct ClientInner {
    transport: Box<dyn Transport>,
    cipher: OnceLock<crate::connection::encryption::SessionCipher>,
    steam_id: AtomicU64,
    session_id: AtomicI32,
    source_job_id: AtomicU64,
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
        let inner = Arc::new(ClientInner {
            transport: Box::new(transport),
            cipher: OnceLock::new(),
            steam_id: AtomicU64::new(0),
            session_id: AtomicI32::new(0),
            source_job_id: AtomicU64::new(1),
        });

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
        let inner = Arc::new(ClientInner {
            transport: Box::new(transport),
            cipher: OnceLock::new(),
            steam_id: AtomicU64::new(0),
            session_id: AtomicI32::new(0),
            source_job_id: AtomicU64::new(1),
        });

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
        // Wait for ChannelEncryptRequest
        let data = self.inner.transport.recv().await?;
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
        self.inner.transport.send(&packet).await?;

        // Wait for ChannelEncryptResult
        let data = self.inner.transport.recv().await?;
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
        let _ = self.inner.cipher.set(cipher);

        debug!("encryption handshake complete");
        Ok(SteamClient {
            inner: self.inner,
            _state: Encrypted,
        })
    }
}

impl ClientInner {
    async fn send_raw(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        let data = msg.to_bytes();
        if let Some(cipher) = self.cipher.get() {
            let encrypted = cipher.encrypt(&data);
            self.transport.send(&encrypted).await
        } else {
            self.transport.send(&data).await
        }
    }

    async fn recv_raw(&self) -> Result<IncomingMsg, Error> {
        let raw = self.transport.recv().await?;
        let data = if let Some(cipher) = self.cipher.get() {
            cipher
                .decrypt(&raw)
                .map_err(|_| ConnectionError::EncryptionFailed)?
        } else {
            raw.to_vec()
        };
        parse_incoming(&data)
    }

    async fn send_hello(&self) -> Result<(), Error> {
        let hello = generated::CMsgClientHello {
            protocol_version: Some(PROTOCOL_VERSION),
        };
        let body = hello.encode_to_vec();
        let msg = ClientMsg::with_body(EMsg::CLIENT_HELLO, &body);
        self.send_raw(&msg).await
    }
}

impl SteamClient<Encrypted> {
    /// Send `CMsgClientHello` and transition to [`Ready`].
    ///
    /// Steam requires a hello message before any service-method call. Calling
    /// `prepare` is the only thing you can do in the `Encrypted` state.
    pub async fn prepare(self) -> Result<SteamClient<Ready>, Error> {
        self.inner.send_hello().await?;
        Ok(SteamClient {
            inner: self.inner,
            _state: Ready,
        })
    }
}

impl SteamClient<Ready> {
    pub async fn login(
        self,
        msg: ClientMsg<'_>,
    ) -> Result<(SteamClient<LoggedIn>, IncomingMsg), Error> {
        self.inner.send_raw(&msg).await?;

        // Process messages until we get LogOnResponse
        loop {
            let incoming = self.inner.recv_raw().await?;
            debug!("login: received emsg={:?}", incoming.emsg);
            match incoming.emsg {
                EMsg::CLIENT_LOG_ON_RESPONSE => {
                    let resp = generated::CMsgClientLogonResponse::decode(&*incoming.body)?;
                    crate::enums::eresult(
                        resp.eresult
                            .ok_or(ConnectionError::MissingField("eresult"))?,
                    )
                    .map_err(ConnectionError::LogonFailed)?;

                    if let Some(sid) = incoming.header.steamid {
                        self.inner.steam_id.store(sid, Ordering::Relaxed);
                    }
                    if let Some(session_id) = incoming.header.client_sessionid {
                        self.inner.session_id.store(session_id, Ordering::Relaxed);
                    }

                    debug!(
                        "logged in, steamid={}",
                        self.inner.steam_id.load(Ordering::Relaxed)
                    );

                    return Ok((
                        SteamClient {
                            inner: self.inner,
                            _state: LoggedIn,
                        },
                        incoming,
                    ));
                }
                EMsg::MULTI => {
                    // Unpack multi and check for logon response inside
                    let msgs = multi::unpack_multi(&incoming.body)?;
                    for sub in msgs {
                        let sub_msg = parse_incoming(&sub)?;
                        if sub_msg.emsg == EMsg::CLIENT_LOG_ON_RESPONSE {
                            let resp = generated::CMsgClientLogonResponse::decode(&*sub_msg.body)?;
                            crate::enums::eresult(
                                resp.eresult
                                    .ok_or(ConnectionError::MissingField("eresult"))?,
                            )
                            .map_err(ConnectionError::LogonFailed)?;

                            if let Some(sid) = sub_msg.header.steamid {
                                self.inner.steam_id.store(sid, Ordering::Relaxed);
                            }
                            if let Some(session_id) = sub_msg.header.client_sessionid {
                                self.inner.session_id.store(session_id, Ordering::Relaxed);
                            }

                            return Ok((
                                SteamClient {
                                    inner: self.inner,
                                    _state: LoggedIn,
                                },
                                sub_msg,
                            ));
                        }
                    }
                }
                _ => {
                    trace!("login: ignoring {:?}", incoming.emsg);
                }
            }
        }
    }

    pub async fn send_msg(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        self.inner.send_raw(msg).await
    }

    pub async fn recv_msg(&self) -> Result<IncomingMsg, Error> {
        self.inner.recv_raw().await
    }

    pub async fn call_service_method_non_authed(
        &self,
        method_name: &str,
        body: &[u8],
    ) -> Result<ServiceResponse, Error> {
        let job_id = self.inner.source_job_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = ClientMsg::with_body(EMsg::SERVICE_METHOD_CALL_FROM_CLIENT_NON_AUTHED, body);
        msg.header.target_job_name = Some(method_name.to_string());
        msg.header.jobid_source = Some(job_id);
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::SERVICE_METHOD_RESPONSE
                && incoming.header.jobid_target == Some(job_id)
            {
                check_service_eresult(&incoming)?;
                return Ok(ServiceResponse {
                    body: incoming.body,
                });
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::SERVICE_METHOD_RESPONSE
                        && sub_msg.header.jobid_target == Some(job_id)
                    {
                        check_service_eresult(&sub_msg)?;
                        return Ok(ServiceResponse { body: sub_msg.body });
                    }
                }
            }
        }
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
        let mut msg = ClientMsg::with_body(emsg, body);
        msg.header.steamid = Some(self.inner.steam_id.load(Ordering::Relaxed));
        msg.header.client_sessionid = Some(self.inner.session_id.load(Ordering::Relaxed));
        msg
    }

    pub async fn send_msg(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        self.inner.send_raw(msg).await
    }

    pub async fn recv_msg(&self) -> Result<IncomingMsg, Error> {
        self.inner.recv_raw().await
    }

    pub async fn send_heartbeat(&self) -> Result<(), Error> {
        let msg = self.make_msg(EMsg::CLIENT_HEART_BEAT, &[]);
        self.inner.send_raw(&msg).await
    }

    pub async fn call_service_method(
        &self,
        method_name: &str,
        body: &[u8],
    ) -> Result<ServiceResponse, Error> {
        let job_id = self.inner.source_job_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = self.make_msg(EMsg::SERVICE_METHOD_CALL_FROM_CLIENT, body);
        msg.header.target_job_name = Some(method_name.to_string());
        msg.header.jobid_source = Some(job_id);
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::SERVICE_METHOD_RESPONSE
                && incoming.header.jobid_target == Some(job_id)
            {
                check_service_eresult(&incoming)?;
                return Ok(ServiceResponse {
                    body: incoming.body,
                });
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::SERVICE_METHOD_RESPONSE
                        && sub_msg.header.jobid_target == Some(job_id)
                    {
                        check_service_eresult(&sub_msg)?;
                        return Ok(ServiceResponse { body: sub_msg.body });
                    }
                }
            }
        }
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
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE {
                // k_EMsgClientPICSAccessTokenResponse
                let resp = generated::CMsgClientPicsAccessTokenResponse::decode(&*incoming.body)?;
                return Ok(resp
                    .app_access_tokens
                    .iter()
                    .map(|t| AccessToken {
                        app_id: AppId(t.appid.unwrap_or(0)), // appid echoed back from our request
                        token: t.access_token.unwrap_or(0),  // 0 = no token needed (free app)
                    })
                    .collect());
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE {
                        let resp =
                            generated::CMsgClientPicsAccessTokenResponse::decode(&*sub_msg.body)?;
                        return Ok(resp
                            .app_access_tokens
                            .iter()
                            .map(|t| AccessToken {
                                app_id: AppId(t.appid.unwrap_or(0)), // appid echoed back from our request
                                token: t.access_token.unwrap_or(0), // 0 = no token needed (free app)
                            })
                            .collect());
                    }
                }
            }
        }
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
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE {
                // k_EMsgClientPICSProductInfoResponse
                let resp = generated::CMsgClientPicsProductInfoResponse::decode(&*incoming.body)?;
                return Ok(resp
                    .apps
                    .iter()
                    .map(|a| AppInfo {
                        app_id: a.appid.map(AppId),
                        change_number: a.change_number,
                        kv_data: a.buffer.clone(),
                    })
                    .collect());
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE {
                        let resp =
                            generated::CMsgClientPicsProductInfoResponse::decode(&*sub_msg.body)?;
                        return Ok(resp
                            .apps
                            .iter()
                            .map(|a| AppInfo {
                                app_id: a.appid.map(AppId),
                                change_number: a.change_number,
                                kv_data: a.buffer.clone(),
                            })
                            .collect());
                    }
                }
            }
        }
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
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE {
                let resp = generated::CMsgClientPicsAccessTokenResponse::decode(&*incoming.body)?;
                return Ok(resp
                    .package_access_tokens
                    .iter()
                    .map(|t| {
                        (
                            PackageId(t.packageid.unwrap_or(0)),
                            t.access_token.unwrap_or(0),
                        )
                    })
                    .collect());
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE {
                        let resp =
                            generated::CMsgClientPicsAccessTokenResponse::decode(&*sub_msg.body)?;
                        return Ok(resp
                            .package_access_tokens
                            .iter()
                            .map(|t| {
                                (
                                    PackageId(t.packageid.unwrap_or(0)),
                                    t.access_token.unwrap_or(0),
                                )
                            })
                            .collect());
                    }
                }
            }
        }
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
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE {
                let resp = generated::CMsgClientPicsProductInfoResponse::decode(&*incoming.body)?;
                debug!(
                    "package response: {} packages, unknown: {:?}",
                    resp.packages.len(),
                    resp.unknown_packageids
                );
                for p in &resp.packages {
                    debug!(
                        "  pkg {}: buffer={} bytes",
                        p.packageid.unwrap_or(0),
                        p.buffer.as_ref().map(|b| b.len()).unwrap_or(0)
                    );
                }
                return Ok(resp
                    .packages
                    .iter()
                    .map(|p| PackageInfo {
                        package_id: p.packageid.map(PackageId),
                        change_number: p.change_number,
                        kv_data: p.buffer.clone(),
                    })
                    .collect());
            }
            debug!("pics_get_package_info: got emsg {:?}", incoming.emsg);
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    debug!("pics_get_package_info multi sub: {:?}", sub_msg.emsg);
                    if sub_msg.emsg == EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE {
                        let resp =
                            generated::CMsgClientPicsProductInfoResponse::decode(&*sub_msg.body)?;
                        debug!(
                            "package response (multi): {} packages, unknown: {:?}",
                            resp.packages.len(),
                            resp.unknown_packageids
                        );
                        return Ok(resp
                            .packages
                            .iter()
                            .map(|p| PackageInfo {
                                package_id: p.packageid.map(PackageId),
                                change_number: p.change_number,
                                kv_data: p.buffer.clone(),
                            })
                            .collect());
                    }
                }
            }
        }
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
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY_RESPONSE {
                return Self::parse_depot_key_response(&incoming.body);
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY_RESPONSE {
                        return Self::parse_depot_key_response(&sub_msg.body);
                    }
                }
            }
        }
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
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::CLIENT_CHECK_APP_BETA_PASSWORD_RESPONSE {
                return Self::parse_beta_password_response(app_id, &incoming.body);
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::CLIENT_CHECK_APP_BETA_PASSWORD_RESPONSE {
                        return Self::parse_beta_password_response(app_id, &sub_msg.body);
                    }
                }
            }
        }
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
        self.inner.send_raw(&msg).await?;

        loop {
            let incoming = self.inner.recv_raw().await?;
            if incoming.emsg == EMsg::CLIENT_PICS_PRIVATE_BETA_RESPONSE {
                return Self::parse_private_beta_response(token.app_id, branch, &incoming.body);
            }
            if incoming.emsg == EMsg::MULTI {
                let msgs = multi::unpack_multi(&incoming.body)?;
                for sub in msgs {
                    let sub_msg = parse_incoming(&sub)?;
                    if sub_msg.emsg == EMsg::CLIENT_PICS_PRIVATE_BETA_RESPONSE {
                        return Self::parse_private_beta_response(
                            token.app_id,
                            branch,
                            &sub_msg.body,
                        );
                    }
                }
            }
        }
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
            header: generated::CMsgProtoBufHeader::default(),
            body,
        }),
        PacketHeader::Extended { header: h, body } => Ok(IncomingMsg {
            emsg: h.emsg,
            is_protobuf: false,
            header: generated::CMsgProtoBufHeader {
                steamid: Some(h.steam_id),
                client_sessionid: Some(h.session_id),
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
