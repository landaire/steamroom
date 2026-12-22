//! A fake Steam for the daemon's worker: scripted connections that count
//! logins and requests. Nothing here touches the network.

#![allow(dead_code, reason = "every test binary uses its own part of this")]

use bytes::Bytes;
use prost::Message;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use steamroom::Error;
use steamroom::client::LoggedIn;
use steamroom::client::SteamClient;
use steamroom::client::msg::ClientMsg;
use steamroom::error::ConnectionError;
use steamroom::generated;
use steamroom::messages::EMsg;
use steamroom::messages::header::PacketHeader;
use steamroom::transport::Transport;
use steamroom_cli::daemon::proto::Event;
use steamroom_cli::daemon::proto::JobId;
use steamroom_cli::daemon::proto::JobKind;
use steamroom_cli::daemon::proto::ManifestsParams;
use steamroom_cli::daemon::proto::PackagesParams;
use steamroom_cli::daemon::proto::Request;
use steamroom_cli::daemon::server::DaemonState;
use steamroom_cli::daemon::server::QueuedJob;
use steamroom_cli::errors::CliError;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// How Steam reacts to the next request on a session.
#[derive(Clone, Copy, Debug)]
pub enum Reaction {
    Answer,
    /// Close the connection instead of answering.
    HangUp,
    /// Keep the connection open and say nothing.
    Silence,
}

/// What the next login attempt meets.
pub enum Login {
    /// A session that reacts to its requests in this order.
    Session(Vec<Reaction>),
    Fails(CliError),
}

#[derive(Default)]
struct Inner {
    logins: VecDeque<Login>,
    attempts: Vec<Instant>,
    /// The requests of all sessions, without hellos, logons, and heartbeats.
    requests: Vec<EMsg>,
    /// Closes the newest session's connection when dropped.
    connection: Option<mpsc::UnboundedSender<Bytes>>,
    /// The ports of the local CDN servers Steam hands out.
    cdn_ports: Vec<u16>,
}

#[derive(Clone, Default)]
pub struct FakeSteam(Arc<Mutex<Inner>>);

impl FakeSteam {
    pub fn new(logins: Vec<Login>) -> Self {
        let steam = Self::default();
        steam.0.lock().unwrap().logins = logins.into();
        steam
    }

    pub fn attempts(&self) -> usize {
        self.0.lock().unwrap().attempts.len()
    }

    /// Seconds after `start` at which logins were attempted.
    pub fn attempts_since(&self, start: Instant) -> Vec<u64> {
        let inner = self.0.lock().unwrap();
        inner
            .attempts
            .iter()
            .filter(|at| **at >= start)
            .map(|at| at.duration_since(start).as_secs())
            .collect()
    }

    pub fn requests(&self) -> Vec<EMsg> {
        self.0.lock().unwrap().requests.clone()
    }

    pub fn set_cdn(&self, ports: Vec<u16>) {
        self.0.lock().unwrap().cdn_ports = ports;
    }

    /// Close the connection of the newest session.
    pub fn hang_up(&self) {
        self.0.lock().unwrap().connection = None;
    }

    pub async fn login(self) -> Result<SteamClient<LoggedIn>, CliError> {
        let (outgoing, incoming) = mpsc::unbounded_channel();
        let reactions = {
            let mut inner = self.0.lock().unwrap();
            inner.attempts.push(Instant::now());
            match inner.logins.pop_front().expect("an unexpected login") {
                Login::Fails(e) => return Err(e),
                Login::Session(reactions) => {
                    inner.connection = Some(outgoing);
                    reactions
                }
            }
        };
        let transport = FakeTransport {
            steam: self,
            reactions: Mutex::new(reactions.into()),
            incoming: tokio::sync::Mutex::new(incoming),
        };
        let (client, _rx) = SteamClient::connect_ws(transport).await?;
        let client = client.prepare().await?;
        let (client, _response) = client.login(ClientMsg::new(EMsg::CLIENT_LOGON)).await?;
        Ok(client)
    }
}

struct FakeTransport {
    steam: FakeSteam,
    reactions: Mutex<VecDeque<Reaction>>,
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Bytes>>,
}

impl Transport for FakeTransport {
    fn send(&self, payload: &[u8]) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>> {
        let request = match PacketHeader::parse(payload) {
            Ok(PacketHeader::Protobuf { header, .. }) => header,
            other => panic!("the client sends protobuf messages, got {other:?}"),
        };
        let emsg = request.emsg;
        let header = request.decode_header().unwrap();
        let mut inner = self.steam.0.lock().unwrap();
        let reaction = match emsg {
            EMsg::CLIENT_HELLO | EMsg::CLIENT_HEART_BEAT => None,
            EMsg::CLIENT_LOGON => Some(Reaction::Answer),
            _ => {
                inner.requests.push(emsg);
                let next = self.reactions.lock().unwrap().pop_front();
                Some(next.expect("an unexpected request"))
            }
        };
        match reaction {
            None | Some(Reaction::Silence) => {}
            Some(Reaction::HangUp) => inner.connection = None,
            Some(Reaction::Answer) => {
                if let Some(connection) = &inner.connection {
                    // Fails when the client is gone and wants no answer.
                    let _ = connection.send(answer(emsg, &header, &inner.cdn_ports).into());
                }
            }
        }
        Box::pin(async { Ok(()) })
    }

    fn recv(&self) -> Pin<Box<dyn Future<Output = Result<Bytes, Error>> + Send + '_>> {
        Box::pin(async {
            let packet = self.incoming.lock().await.recv().await;
            packet.ok_or_else(|| ConnectionError::Disconnected.into())
        })
    }
}

fn answer(request: EMsg, header: &generated::CMsgProtoBufHeader, cdn_ports: &[u16]) -> Vec<u8> {
    let (emsg, body) = match request {
        EMsg::CLIENT_LOGON => (
            EMsg::CLIENT_LOG_ON_RESPONSE,
            generated::CMsgClientLogonResponse {
                eresult: Some(1),
                legacy_out_of_game_heartbeat_seconds: Some(9),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        EMsg::CLIENT_PICS_ACCESS_TOKEN_REQUEST => (
            EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE,
            generated::CMsgClientPicsAccessTokenResponse::default().encode_to_vec(),
        ),
        EMsg::CLIENT_PICS_PRODUCT_INFO_REQUEST => (
            EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE,
            generated::CMsgClientPicsProductInfoResponse::default().encode_to_vec(),
        ),
        EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY => (
            EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY_RESPONSE,
            generated::CMsgClientGetDepotDecryptionKeyResponse {
                eresult: Some(1),
                depot_id: None,
                depot_encryption_key: Some(vec![7; 32]),
            }
            .encode_to_vec(),
        ),
        // The CDN servers, or an empty response to any other method.
        EMsg::SERVICE_METHOD_CALL_FROM_CLIENT => (
            EMsg::SERVICE_METHOD_RESPONSE,
            match header.target_job_name() {
                "ContentServerDirectory.GetServersForSteamPipe#1" => cdn_servers(cdn_ports),
                _ => Vec::new(),
            },
        ),
        other => panic!("no scripted answer to {other:?}"),
    };
    let mut msg = ClientMsg::with_body(emsg, &body);
    msg.header.jobid_target = header.jobid_source;
    msg.to_bytes()
}

fn cdn_servers(ports: &[u16]) -> Vec<u8> {
    generated::CContentServerDirectoryGetServersForSteamPipeResponse {
        servers: ports
            .iter()
            .map(|port| generated::CContentServerDirectoryServerInfo {
                host: Some(format!("127.0.0.1:{port}")),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
    .encode_to_vec()
}

/// A job of one request. It succeeds when Steam answers.
pub fn packages_job() -> (JobKind, Request) {
    let request = Request::Packages {
        args: PackagesParams {
            packages: vec![1],
            format: None,
        },
        priority: false,
    };
    (JobKind::Packages, request)
}

/// A job of two requests. The fake Steam knows no apps, so it fails after
/// the second answer.
pub fn manifests_job() -> (JobKind, Request) {
    let request = Request::Manifests {
        args: ManifestsParams {
            app: 1,
            branch: None,
            branch_password: None,
            format: None,
        },
        priority: false,
    };
    (JobKind::Manifests, request)
}

pub async fn submit(state: &DaemonState, (kind, request): (JobKind, Request)) -> JobId {
    let job_id = state.allocate_job_id();
    state
        .enqueue(QueuedJob {
            job_id,
            kind,
            request,
            priority: false,
            submitted_at: 0,
            cancel: Default::default(),
            args_summary: String::new(),
        })
        .await
        .expect("accepting");
    job_id
}

/// Submit a job and wait until it finished.
pub async fn run(state: &DaemonState, job: (JobKind, Request)) -> JobId {
    let mut events = state.events.subscribe();
    let id = submit(state, job).await;
    loop {
        if let Event::JobFinished { job_id, .. } = events.recv().await.expect("worker runs")
            && job_id == id
        {
            return id;
        }
    }
}
