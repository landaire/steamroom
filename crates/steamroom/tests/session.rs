//! The session of a logged-in client over a fake connection, on paused time:
//! heartbeats, the end of the session, deadlines, and which call gets which
//! answer.

use bytes::Bytes;
use prost::Message;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use steamroom::Error;
use steamroom::client::LoggedIn;
use steamroom::client::SessionEnd;
use steamroom::client::SteamClient;
use steamroom::client::msg::ClientMsg;
use steamroom::connection::framing::Frame;
use steamroom::depot::AppId;
use steamroom::depot::DepotId;
use steamroom::depot::PackageId;
use steamroom::enums::EResultError;
use steamroom::error::ConnectionError;
use steamroom::generated;
use steamroom::messages::EMsg;
use steamroom::messages::header::PacketHeader;
use steamroom::transport::Transport;
use steamroom::transport::capture::CaptureFile;
use steamroom::transport::capture::CapturedPacket;
use steamroom::transport::replay::ReplayTransport;
use steamroom::transport::tcp::TcpTransport;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::timeout;

const HOUR: Duration = Duration::from_secs(3600);

/// A message the client sent.
#[derive(Clone)]
struct Sent {
    emsg: EMsg,
    job_id: Option<u64>,
    at: Instant,
}

struct FakeTransport {
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Bytes>>,
    sent: Arc<Mutex<Vec<Sent>>>,
}

/// Steam's end of a [`FakeTransport`]. Dropping it closes the connection.
struct FakeSteam {
    outgoing: mpsc::UnboundedSender<Bytes>,
    sent: Arc<Mutex<Vec<Sent>>>,
}

impl Transport for FakeTransport {
    fn send(&self, payload: &[u8]) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>> {
        let header = match PacketHeader::parse(payload) {
            Ok(PacketHeader::Protobuf { header, .. }) => header,
            other => panic!("the client sends protobuf messages, got {other:?}"),
        };
        self.sent.lock().unwrap().push(Sent {
            emsg: header.emsg,
            job_id: header.decode_header().unwrap().jobid_source,
            at: Instant::now(),
        });
        Box::pin(async { Ok(()) })
    }

    fn recv(&self) -> Pin<Box<dyn Future<Output = Result<Bytes, Error>> + Send + '_>> {
        Box::pin(async {
            let packet = self.incoming.lock().await.recv().await;
            packet.ok_or_else(|| ConnectionError::Disconnected.into())
        })
    }
}

fn fake() -> (FakeTransport, FakeSteam) {
    let (outgoing, incoming) = mpsc::unbounded_channel();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let transport = FakeTransport {
        incoming: tokio::sync::Mutex::new(incoming),
        sent: Arc::clone(&sent),
    };
    (transport, FakeSteam { outgoing, sent })
}

impl FakeSteam {
    fn push(&self, packet: Vec<u8>) {
        self.outgoing.send(packet.into()).expect("connection open");
    }

    /// Seconds after `start` at which heartbeats arrived.
    fn heartbeats(&self, start: Instant) -> Vec<u64> {
        let sent = self.sent.lock().unwrap();
        sent.iter()
            .filter(|sent| sent.emsg == EMsg::CLIENT_HEART_BEAT)
            .map(|sent| sent.at.duration_since(start).as_secs())
            .collect()
    }

    /// The job ids of the calls sent as `emsg`, in order.
    fn jobs(&self, emsg: EMsg) -> Vec<u64> {
        let sent = self.sent.lock().unwrap();
        sent.iter()
            .filter(|sent| sent.emsg == emsg)
            .map(|sent| sent.job_id.expect("a call has a job id"))
            .collect()
    }
}

fn proto(emsg: EMsg, body: &impl Message) -> Vec<u8> {
    ClientMsg::with_body(emsg, &body.encode_to_vec()).to_bytes()
}

/// A message addressed to the job of a call.
fn for_job(job_id: u64, emsg: EMsg, body: &impl Message) -> Vec<u8> {
    let body = body.encode_to_vec();
    let mut msg = ClientMsg::with_body(emsg, &body);
    msg.header.jobid_target = Some(job_id);
    msg.to_bytes()
}

/// A message in the struct form, with the header Steam uses on a session.
fn structured(emsg: EMsg, body: &[i32]) -> Vec<u8> {
    let mut packet = emsg.0.to_le_bytes().to_vec();
    packet.push(36);
    packet.extend(2u16.to_le_bytes());
    packet.extend(u64::MAX.to_le_bytes());
    packet.extend(u64::MAX.to_le_bytes());
    packet.push(239);
    packet.extend(0u64.to_le_bytes());
    packet.extend(0i32.to_le_bytes());
    packet.extend(body.iter().flat_map(|v| v.to_le_bytes()));
    packet
}

fn logon_response(heartbeat: Option<i32>) -> Vec<u8> {
    proto(
        EMsg::CLIENT_LOG_ON_RESPONSE,
        &generated::CMsgClientLogonResponse {
            eresult: Some(1),
            legacy_out_of_game_heartbeat_seconds: heartbeat,
            ..Default::default()
        },
    )
}

fn token_response(app: u32, token: u64) -> Vec<u8> {
    use generated::c_msg_client_pics_access_token_response::AppToken;
    proto(
        EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE,
        &generated::CMsgClientPicsAccessTokenResponse {
            app_access_tokens: vec![AppToken {
                appid: Some(app),
                access_token: Some(token),
            }],
            ..Default::default()
        },
    )
}

async fn try_login(transport: impl Transport) -> Result<SteamClient<LoggedIn>, Error> {
    let (client, _rx) = SteamClient::connect_ws(transport).await?;
    let client = client.prepare().await?;
    let (client, _response) = client.login(ClientMsg::new(EMsg::CLIENT_LOGON)).await?;
    Ok(client)
}

async fn logged_in(heartbeat: Option<i32>) -> (SteamClient<LoggedIn>, FakeSteam) {
    let (transport, steam) = fake();
    steam.push(logon_response(heartbeat));
    let client = try_login(transport).await.expect("login");
    (client, steam)
}

#[tokio::test(start_paused = true)]
async fn heartbeats_follow_the_interval_of_the_logon_response() {
    let (_client, steam) = logged_in(Some(9)).await;
    let start = Instant::now();
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(steam.heartbeats(start), vec![9, 18, 27, 36]);
}

#[tokio::test(start_paused = true)]
async fn no_heartbeat_is_sent_during_the_login() {
    let (transport, steam) = fake();
    let start = Instant::now();
    let login = tokio::spawn(try_login(transport));
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(steam.heartbeats(start), Vec::<u64>::new());

    steam.push(logon_response(Some(3)));
    let _client = login.await.unwrap().expect("login");
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(steam.heartbeats(start), vec![11]);
}

#[tokio::test(start_paused = true)]
async fn a_new_rate_from_steam_replaces_the_interval() {
    let (_client, steam) = logged_in(Some(10)).await;
    let start = Instant::now();
    tokio::time::sleep(Duration::from_secs(14)).await;
    steam.push(structured(EMsg::CLIENT_SET_HEARTBEAT_RATE, &[3, 60]));
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(steam.heartbeats(start), vec![10, 17, 20]);
}

#[tokio::test(start_paused = true)]
async fn a_missing_interval_sends_nothing_until_steam_sets_one() {
    let (_client, steam) = logged_in(None).await;
    let start = Instant::now();
    tokio::time::sleep(Duration::from_secs(100)).await;
    assert_eq!(steam.heartbeats(start), Vec::<u64>::new());
    steam.push(structured(EMsg::CLIENT_SET_HEARTBEAT_RATE, &[30]));
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(steam.heartbeats(start), vec![130]);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_last_clone_stops_the_task_and_closes_the_connection() {
    let (client, steam) = logged_in(Some(10)).await;
    let start = Instant::now();
    let clone = client.clone();
    drop(client);
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert_eq!(steam.heartbeats(start), vec![10]);

    drop(clone);
    timeout(Duration::from_secs(1), steam.outgoing.closed())
        .await
        .expect("the transport is dropped with the client");
    tokio::time::sleep(HOUR).await;
    assert_eq!(steam.heartbeats(start), vec![10]);
}

#[tokio::test(start_paused = true)]
async fn a_connection_lost_while_idle_ends_the_session() {
    let (client, steam) = logged_in(Some(10)).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(client.session_end().is_none());

    drop(steam);
    let end = timeout(Duration::from_secs(1), client.closed())
        .await
        .expect("noticed without a call");
    assert!(matches!(end, SessionEnd::ConnectionLost(_)), "{end:?}");

    let err = client.app_access_token(AppId(1)).await.unwrap_err();
    assert!(
        matches!(err, Error::Connection(ConnectionError::SessionEnded(_))),
        "{err:?}"
    );
    assert_eq!(client.answered_calls(), 1, "only the logon was answered");
}

#[tokio::test(start_paused = true)]
async fn a_logoff_ends_the_session_and_fails_the_waiting_call() {
    let (client, steam) = logged_in(Some(10)).await;
    let caller = client.clone();
    let call = tokio::spawn(async move { caller.app_access_token(AppId(1)).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    steam.push(proto(
        EMsg::CLIENT_LOGGED_OFF,
        &generated::CMsgClientLoggedOff { eresult: Some(34) },
    ));

    let err = call.await.unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            Error::Connection(ConnectionError::SessionEnded(SessionEnd::LoggedOff(
                EResultError::LogonSessionReplaced
            )))
        ),
        "{err:?}"
    );
    let start = Instant::now();
    tokio::time::sleep(HOUR).await;
    assert_eq!(steam.heartbeats(start), Vec::<u64>::new());
}

fn is_unresponsive(err: &Error) -> bool {
    matches!(
        err,
        Error::Connection(ConnectionError::SessionEnded(SessionEnd::Unresponsive(_)))
    )
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_call_ends_the_session_after_ten_seconds() {
    let (client, steam) = logged_in(Some(9)).await;
    // Silence alone is no reason: a session without calls, as during a long
    // download, stays up.
    tokio::time::sleep(HOUR).await;
    assert!(client.session_end().is_none());

    let start = Instant::now();
    let err = client.app_access_token(AppId(1)).await.unwrap_err();
    assert!(is_unresponsive(&err), "{err:?}");
    assert_eq!(start.elapsed().as_secs(), 10);
    assert_eq!(client.answered_calls(), 1, "only the logon was answered");

    let next = client.app_access_token(AppId(1)).await.unwrap_err();
    assert!(is_unresponsive(&next), "{next:?}");
    assert_eq!(start.elapsed().as_secs(), 10, "the session is over");
    drop(steam);
}

/// A logged-in client over the framing of the TCP transport, and Steam's end
/// of the stream.
async fn logged_in_over_stream() -> (SteamClient<LoggedIn>, tokio::io::DuplexStream) {
    let (stream, mut steam) = tokio::io::duplex(64 * 1024);
    let response = Frame::encode(&logon_response(None));
    steam.write_all(&response).await.unwrap();
    let client = try_login(TcpTransport::from_stream(stream))
        .await
        .expect("login");
    (client, steam)
}

/// The transport hands over a message only when it is complete, which takes
/// longer than a call waits.
#[tokio::test(start_paused = true)]
async fn an_answer_that_trickles_in_is_waited_for() {
    let (client, mut steam) = logged_in_over_stream().await;
    let start = Instant::now();
    let answer = async {
        let frame = Frame::encode(&token_response(7, 99));
        let (first, rest) = frame.split_at(frame.len() - 10);
        steam.write_all(first).await.unwrap();
        for byte in rest {
            tokio::time::sleep(Duration::from_secs(3)).await;
            steam.write_all(&[*byte]).await.unwrap();
        }
    };
    let (token, ()) = tokio::join!(client.app_access_token(AppId(7)), answer);
    assert_eq!(token.unwrap().token, 99);
    assert_eq!(start.elapsed().as_secs(), 30);
    assert!(client.session_end().is_none());
}

/// The peer goes silent in the middle of a message, or sends small messages
/// that answer nothing.
#[tokio::test(start_paused = true)]
async fn a_peer_that_does_not_answer_still_ends_the_session() {
    let (client, mut steam) = logged_in_over_stream().await;
    let start = Instant::now();
    let answer = async {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let frame = Frame::encode(&token_response(7, 99));
        steam.write_all(&frame[..20]).await.unwrap();
    };
    let (token, ()) = tokio::join!(client.app_access_token(AppId(7)), answer);
    assert!(is_unresponsive(&token.unwrap_err()));
    assert_eq!(start.elapsed().as_secs(), 14);

    let (client, mut steam) = logged_in_over_stream().await;
    let start = Instant::now();
    let nothing = proto(
        EMsg::CLIENT_PERSONA_STATE,
        &generated::CMsgClientHeartBeat::default(),
    );
    let chatter = async {
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if steam.write_all(&Frame::encode(&nothing)).await.is_err() {
                break;
            }
        }
    };
    let call = async {
        let token = client.app_access_token(AppId(7)).await;
        (token, start.elapsed().as_secs())
    };
    let ((token, waited), ()) = tokio::join!(call, chatter);
    assert!(is_unresponsive(&token.unwrap_err()));
    assert_eq!(waited, 10);
}

#[tokio::test(start_paused = true)]
async fn a_call_steam_is_working_on_gets_more_time() {
    let (client, steam) = logged_in(Some(9)).await;
    let nothing = generated::CMsgClientHeartBeat::default();
    let answers = async {
        tokio::time::sleep(Duration::from_secs(8)).await;
        let job = steam.jobs(EMsg::CLIENT_PICS_ACCESS_TOKEN_REQUEST)[0];
        steam.push(for_job(job, EMsg::JOB_HEARTBEAT, &nothing));
        tokio::time::sleep(Duration::from_secs(8)).await;
        steam.push(token_response(7, 99));
    };
    let (token, ()) = tokio::join!(client.app_access_token(AppId(7)), answers);
    assert_eq!(token.unwrap().token, 99);
}

#[tokio::test(start_paused = true)]
async fn a_failed_job_fails_its_call_and_keeps_the_session() {
    let (client, steam) = logged_in(Some(9)).await;
    let nothing = generated::CMsgClientHeartBeat::default();
    let answers = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let job = steam.jobs(EMsg::CLIENT_PICS_ACCESS_TOKEN_REQUEST)[0];
        steam.push(for_job(job, EMsg::DEST_JOB_FAILED, &nothing));
    };
    let (token, ()) = tokio::join!(client.app_access_token(AppId(7)), answers);
    let err = token.unwrap_err();
    assert!(
        matches!(err, Error::Connection(ConnectionError::RequestFailed)),
        "{err:?}"
    );
    assert!(client.session_end().is_none());
    assert_eq!(client.answered_calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_silent_peer_does_not_hang_the_handshake_or_the_login() {
    let start = Instant::now();
    let (transport, _steam) = fake();
    let (client, _rx) = SteamClient::connect(transport).await.unwrap();
    let handshake = client.encrypt().await.err().expect("no answer");
    let (transport, _steam) = fake();
    let login = try_login(transport).await.err().expect("no answer");
    for err in [handshake, login] {
        assert!(
            matches!(err, Error::Connection(ConnectionError::NoAnswer)),
            "{err:?}"
        );
    }
    assert_eq!(start.elapsed().as_secs(), 20);
}

fn depot_key(depot: u32) -> generated::CMsgClientGetDepotDecryptionKeyResponse {
    generated::CMsgClientGetDepotDecryptionKeyResponse {
        eresult: Some(1),
        depot_id: Some(depot),
        depot_encryption_key: Some(vec![depot as u8; 32]),
    }
}

/// Steam names no job in these answers; the ids in the body tell them apart.
#[tokio::test(start_paused = true)]
async fn answers_in_reverse_order_are_matched_by_the_ids_they_echo() {
    let (client, steam) = logged_in(Some(9)).await;
    let answers = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        for depot in [2, 1] {
            steam.push(proto(
                EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY_RESPONSE,
                &depot_key(depot),
            ));
        }
        use generated::c_msg_client_pics_access_token_response::PackageToken;
        steam.push(proto(
            EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE,
            &generated::CMsgClientPicsAccessTokenResponse {
                package_access_tokens: vec![PackageToken {
                    packageid: Some(7),
                    access_token: Some(70),
                }],
                ..Default::default()
            },
        ));
        steam.push(token_response(8, 80));
        steam.push(token_response(7, 77));
    };
    let (key1, key2, app7, app8, package7, ()) = tokio::join!(
        client.get_depot_decryption_key(DepotId(1), AppId(1)),
        client.get_depot_decryption_key(DepotId(2), AppId(1)),
        client.app_access_token(AppId(7)),
        client.app_access_token(AppId(8)),
        client.pics_get_package_access_tokens(&[PackageId(7)]),
        answers
    );
    assert_eq!(key1.unwrap().0, [1; 32]);
    assert_eq!(key2.unwrap().0, [2; 32]);
    assert_eq!(app7.unwrap().token, 77);
    assert_eq!(app8.unwrap().token, 80);
    assert_eq!(package7.unwrap(), vec![(PackageId(7), 70)]);
}

/// The answer to a branch password echoes nothing, so only the job id tells
/// two of them apart.
#[tokio::test(start_paused = true)]
async fn answers_in_reverse_order_are_matched_by_job_id() {
    let (client, steam) = logged_in(Some(9)).await;
    let answers = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let jobs = steam.jobs(EMsg::CLIENT_CHECK_APP_BETA_PASSWORD);
        for (job, branch) in [(jobs[1], "second"), (jobs[0], "first")] {
            use generated::c_msg_client_check_app_beta_password_response::BetaPassword;
            steam.push(for_job(
                job,
                EMsg::CLIENT_CHECK_APP_BETA_PASSWORD_RESPONSE,
                &generated::CMsgClientCheckAppBetaPasswordResponse {
                    eresult: Some(1),
                    betapasswords: vec![BetaPassword {
                        betaname: Some(branch.to_owned()),
                        betapassword: Some("00".repeat(32)),
                        betadescription: None,
                    }],
                },
            ));
        }
    };
    let (first, second, ()) = tokio::join!(
        client.check_app_beta_password(AppId(1), "a"),
        client.check_app_beta_password(AppId(1), "b"),
        answers
    );
    assert_eq!(first.unwrap()[0].name, "first");
    assert_eq!(second.unwrap()[0].name, "second");
}

/// Before, each call read the connection itself and dropped the messages of
/// the others.
#[tokio::test(start_paused = true)]
async fn concurrent_calls_get_their_own_answers() {
    let (client, steam) = logged_in(Some(10)).await;
    let tokens = client.pics_get_access_tokens(&[AppId(7)]);
    let packages = client.pics_get_package_info(&[]);
    let answers = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        steam.push(proto(
            EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE,
            &generated::CMsgClientPicsProductInfoResponse::default(),
        ));
        steam.push(token_response(7, 99));
    };
    let (tokens, packages, ()) = tokio::join!(tokens, packages, answers);
    assert_eq!(tokens.unwrap()[0].token, 99);
    assert!(packages.unwrap().is_empty());
    assert_eq!(client.answered_calls(), 3);
}

/// A message nobody asked for stays readable, also one that came packed with
/// the logon response.
#[tokio::test(start_paused = true)]
async fn unclaimed_messages_are_kept_for_recv_msg() {
    let (transport, steam) = fake();
    let mut packed = Vec::new();
    for packet in [
        logon_response(Some(10)),
        proto(
            EMsg::CLIENT_LICENSE_LIST,
            &generated::CMsgClientHeartBeat::default(),
        ),
    ] {
        packed.extend((packet.len() as u32).to_le_bytes());
        packed.extend(packet);
    }
    steam.push(proto(
        EMsg::MULTI,
        &generated::CMsgMulti {
            message_body: Some(packed),
            ..Default::default()
        },
    ));
    let client = try_login(transport).await.expect("login");
    let msg = timeout(HOUR, client.recv_msg()).await.unwrap().unwrap();
    assert_eq!(msg.emsg, EMsg::CLIENT_LICENSE_LIST);
}

/// A recording holds the answers without their questions, so reading it
/// ahead of the calls would lose them.
#[tokio::test(start_paused = true)]
async fn a_replayed_session_answers_calls_in_order() {
    let mut capture = CaptureFile::new("replay");
    for packet in [
        logon_response(Some(10)),
        token_response(7, 1),
        token_response(8, 2),
    ] {
        let seq = capture.packets.len() as u32;
        capture.packets.push(CapturedPacket::new(seq, &packet));
    }
    let client = try_login(ReplayTransport::from_capture(capture))
        .await
        .expect("login");
    tokio::time::sleep(HOUR).await;
    assert_eq!(client.app_access_token(AppId(7)).await.unwrap().token, 1);
    assert_eq!(client.app_access_token(AppId(8)).await.unwrap().token, 2);
}
