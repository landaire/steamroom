//! Entering a Steam Guard code while the login polls for tokens. Both calls
//! share one connection, and Steam answers them in either order.

use prost::Message;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;
use steamroom::Error;
use steamroom::client::Ready;
use steamroom::client::SteamClient;
use steamroom::client::msg::ClientMsg;
use steamroom::error::ConnectionError;
use steamroom::generated;
use steamroom::messages::EMsg;
use steamroom::messages::header::PacketHeader;
use steamroom::transport::Transport;
use steamroom::types::SteamId;
use steamroom_client::login::CredentialsLoginFlow;
use steamroom_client::login::GuardType;
use steamroom_client::login::PreparedLoginBuilder;
use tokio::sync::mpsc;

const POLL: &str = "Authentication.PollAuthSessionStatus#1";
const SUBMIT: &str = "Authentication.UpdateAuthSessionWithSteamGuardCode#1";
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Which of the two pending calls Steam answers first.
#[derive(Clone, Copy, Debug)]
enum First {
    Poll,
    Submit,
}

/// Answers the calls of an auth flow at once, but holds the poll and the
/// code until both are there.
struct FakeSteam {
    first: First,
    code_kind: GuardType,
    /// The job ids of the held calls.
    poll: Mutex<Option<u64>>,
    submit: Mutex<Option<u64>>,
    answers: mpsc::UnboundedSender<Vec<u8>>,
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
}

impl FakeSteam {
    fn answer(&self, job: u64, body: &impl Message) {
        let body = body.encode_to_vec();
        let mut msg = ClientMsg::with_body(EMsg::SERVICE_METHOD_RESPONSE, &body);
        msg.header.jobid_target = Some(job);
        msg.header.eresult = Some(1);
        self.answers.send(msg.to_bytes()).unwrap();
    }

    fn answer_held(&self) {
        let (Some(poll), Some(submit)) = (*self.poll.lock().unwrap(), *self.submit.lock().unwrap())
        else {
            return;
        };
        let tokens = generated::CAuthenticationPollAuthSessionStatusResponse {
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            ..Default::default()
        };
        let accepted = generated::CAuthenticationUpdateAuthSessionWithSteamGuardCodeResponse {
            ..Default::default()
        };
        match self.first {
            First::Poll => {
                self.answer(poll, &tokens);
                self.answer(submit, &accepted);
            }
            First::Submit => {
                self.answer(submit, &accepted);
                self.answer(poll, &tokens);
            }
        }
    }

    fn receive(&self, payload: &[u8]) {
        let Ok(PacketHeader::Protobuf { header, .. }) = PacketHeader::parse(payload) else {
            panic!("the client sends protobuf messages");
        };
        let header = header.decode_header().unwrap();
        // The hello is no call.
        let Some(method) = header.target_job_name.as_deref() else {
            return;
        };
        let job = header.jobid_source.expect("a call has a job id");
        match method {
            "Authentication.GetPasswordRSAPublicKey#1" => self.answer(
                job,
                &generated::CAuthenticationGetPasswordRsaPublicKeyResponse {
                    // Any odd number of 2048 bits encrypts.
                    publickey_mod: Some("c1".repeat(256)),
                    publickey_exp: Some("010001".into()),
                    timestamp: Some(1),
                },
            ),
            "Authentication.BeginAuthSessionViaCredentials#1" => self.answer(
                job,
                &generated::CAuthenticationBeginAuthSessionViaCredentialsResponse {
                    client_id: Some(1),
                    request_id: Some(vec![2]),
                    interval: Some(POLL_INTERVAL.as_secs_f32()),
                    steamid: Some(3),
                    allowed_confirmations: [self.code_kind, GuardType::DeviceConfirmation]
                        .into_iter()
                        .map(|kind| generated::CAuthenticationAllowedConfirmation {
                            confirmation_type: Some(kind.to_proto()),
                            associated_message: None,
                        })
                        .collect(),
                    ..Default::default()
                },
            ),
            "Authentication.BeginAuthSessionViaQR#1" => self.answer(
                job,
                &generated::CAuthenticationBeginAuthSessionViaQrResponse {
                    client_id: Some(1),
                    challenge_url: Some("https://s.team/q/1".into()),
                    request_id: Some(vec![2]),
                    interval: Some(POLL_INTERVAL.as_secs_f32()),
                    ..Default::default()
                },
            ),
            POLL => {
                *self.poll.lock().unwrap() = Some(job);
                self.answer_held();
            }
            SUBMIT => {
                *self.submit.lock().unwrap() = Some(job);
                self.answer_held();
            }
            other => panic!("no scripted answer to {other}"),
        }
    }
}

impl Transport for FakeSteam {
    fn send(&self, payload: &[u8]) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>> {
        self.receive(payload);
        Box::pin(async { Ok(()) })
    }

    fn recv(&self) -> Pin<Box<dyn Future<Output = Result<bytes::Bytes, Error>> + Send + '_>> {
        Box::pin(async {
            let packet = self.incoming.lock().await.recv().await;
            packet
                .map(Into::into)
                .ok_or_else(|| ConnectionError::Disconnected.into())
        })
    }
}

async fn connect(first: First, code_kind: GuardType) -> SteamClient<Ready> {
    let (answers, incoming) = mpsc::unbounded_channel();
    let steam = FakeSteam {
        first,
        code_kind,
        poll: Mutex::new(None),
        submit: Mutex::new(None),
        answers,
        incoming: tokio::sync::Mutex::new(incoming),
    };
    let (client, _rx) = SteamClient::connect_ws(steam).await.unwrap();
    client.prepare().await.unwrap()
}

/// Run `poll` until its request is out and unanswered, then leave it pending
/// while `submit` runs, as the CLI does when the user enters a code.
async fn submit_during_poll<P, S>(
    poll: impl Future<Output = P>,
    submit: impl Future<Output = S>,
) -> (P, S) {
    let mut poll = std::pin::pin!(poll);
    tokio::select! {
        biased;
        _ = &mut poll => panic!("the poll is not answered yet"),
        () = tokio::time::sleep(POLL_INTERVAL * 2) => {}
    }
    let submitted = submit.await;
    (poll.await, submitted)
}

async fn check_code(kind: GuardType) {
    for first in [First::Poll, First::Submit] {
        let client = connect(first, kind).await;
        let flow = PreparedLoginBuilder::new(client)
            .with_credentials("account", "password")
            .begin()
            .await
            .unwrap();
        let CredentialsLoginFlow::NeedsConfirmation(challenge) = flow else {
            panic!("Steam asked for a confirmation");
        };
        let (tokens, submitted) = submit_during_poll(
            challenge.wait_for_tokens(),
            challenge.submit_code("ABCDE", kind),
        )
        .await;
        submitted.unwrap_or_else(|e| panic!("{first:?} first: {e}"));
        let tokens = tokens.unwrap_or_else(|e| panic!("{first:?} first: {e}"));
        assert_eq!(tokens.refresh_token, "refresh");
    }
}

#[tokio::test(start_paused = true)]
async fn a_mobile_code_during_a_poll() {
    check_code(GuardType::DeviceCode).await;
}

#[tokio::test(start_paused = true)]
async fn an_email_code_during_a_poll() {
    check_code(GuardType::EmailCode).await;
}

/// The QR flow has no code to submit itself; the other call comes from a
/// clone of its client.
#[tokio::test(start_paused = true)]
async fn another_call_during_a_qr_poll() {
    for first in [First::Poll, First::Submit] {
        let client = connect(first, GuardType::DeviceCode).await;
        let flow = PreparedLoginBuilder::new(client.clone())
            .with_qr()
            .begin()
            .await
            .unwrap();
        let (approved, submitted) = submit_during_poll(
            flow.wait_for_scan(),
            client.submit_steam_guard_code(
                steamroom::auth::AuthClientId::new(1),
                SteamId::new(3),
                "ABCDE",
                GuardType::DeviceCode,
            ),
        )
        .await;
        submitted.unwrap_or_else(|e| panic!("{first:?} first: {e}"));
        let approved = approved.unwrap_or_else(|e| panic!("{first:?} first: {e}"));
        assert_eq!(approved.tokens().refresh_token, "refresh");
    }
}
