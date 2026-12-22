//! The background half of a client, from the hello on. One task per
//! connection is its only reader: it hands answers to the calls waiting for
//! them, sends the heartbeats Steam asks for once logged in, and notices
//! when the session ends.

use super::IncomingMsg;
use super::Link;
use super::answer::CALL_TIMEOUT;
use super::answer::Expected;
use super::msg::ClientMsg;
use crate::enums::EResultError;
use crate::error::ConnectionError;
use crate::error::Error;
use crate::generated;
use crate::messages::EMsg;
use prost::Message;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::debug;
use tracing::warn;

/// Messages no call waited for, kept for `recv_msg`. Most clients never call
/// it, so the oldest are dropped instead of growing for the life of a session.
const UNCLAIMED_MAX: usize = 256;

/// Why a logged-in session is over. A client whose session ended stays
/// unusable; log in again on a new connection.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionEnd {
    /// Steam sent `ClientLoggedOff` with this result.
    #[error("Steam logged the session off: {0}")]
    LoggedOff(EResultError),

    /// Steam sent `ClientLoggedOff` without an error result.
    #[error("Steam logged the session off")]
    LoggedOffWithoutError,

    /// Reading from or writing to the connection failed.
    #[error("connection lost: {0}")]
    ConnectionLost(#[source] Arc<Error>),

    /// The connection is open, but Steam did not answer a call or take a
    /// message in time.
    #[error("Steam did not respond for {}s", .0.as_secs())]
    Unresponsive(Duration),

    /// The tokio runtime the client logged in on was shut down.
    #[error("the runtime driving the session shut down")]
    RuntimeStopped,
}

impl SessionEnd {
    fn lost(e: Error) -> Self {
        Self::ConnectionLost(Arc::new(e))
    }

    fn from_logged_off(msg: &IncomingMsg) -> Self {
        let code = if msg.is_protobuf {
            match generated::CMsgClientLoggedOff::decode(&*msg.body) {
                // `eresult()` applies the default of the .proto file.
                Ok(body) => body.eresult(),
                Err(_) => return Self::LoggedOffWithoutError,
            }
        } else {
            match leading_i32(&msg.body) {
                Some(code) => code,
                None => return Self::LoggedOffWithoutError,
            }
        };
        match crate::enums::eresult(code) {
            Ok(()) => Self::LoggedOffWithoutError,
            Err(result) => Self::LoggedOff(result),
        }
    }
}

struct Waiter {
    expected: Expected,
    tx: oneshot::Sender<IncomingMsg>,
    /// Told when Steam reports that it is still working on the call.
    progress: Arc<Notify>,
}

struct Shared {
    link: Arc<Link>,
    /// Calls waiting for an answer, oldest first. `end` changes only under
    /// this lock, so a call either registers before the end and is woken by
    /// it, or sees it.
    waiters: Mutex<Vec<Waiter>>,
    unclaimed: async_channel::Sender<IncomingMsg>,
    end: watch::Sender<Option<SessionEnd>>,
}

impl Shared {
    fn waiters(&self) -> MutexGuard<'_, Vec<Waiter>> {
        self.waiters.lock().expect("no code panics under this lock")
    }

    /// End the session. Only the first reason is kept.
    fn finish(&self, end: SessionEnd) -> bool {
        let mut waiters = self.waiters();
        let first = self.end.send_if_modified(|current| {
            let first = current.is_none();
            if first {
                *current = Some(end);
            }
            first
        });
        waiters.clear();
        self.unclaimed.close();
        first
    }

    fn finish_logged(&self, end: SessionEnd) {
        let text = end.to_string();
        if !self.finish(end) {
            return;
        }
        if self.link.is_logged_in() {
            warn!("Steam session ended: {text}");
        } else {
            // The login in progress fails and reports it.
            debug!("connection ended before the login: {text}");
        }
    }

    fn deliver(&self, msg: IncomingMsg) {
        let waiter = {
            let mut waiters = self.waiters();
            // A cancelled call leaves its closed sender behind.
            waiters.retain(|w| !w.tx.is_closed());
            for waiter in waiters.iter().filter(|w| w.expected.is_progress(&msg)) {
                waiter.progress.notify_one();
            }
            waiters
                .iter()
                .position(|w| w.expected.matches(&msg, true))
                .map(|i| waiters.remove(i))
        };
        match waiter {
            // Fails only when the call was cancelled just now: nobody wants
            // its answer.
            Some(waiter) => drop(waiter.tx.send(msg)),
            // Fails only after the end, when nothing is delivered anymore.
            None => drop(self.unclaimed.force_send(msg)),
        }
    }
}

/// Ends the session when its task is dropped before it finished, so a call
/// on a client that outlives the runtime fails instead of waiting forever.
struct EndOnDrop(Arc<Shared>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.finish(SessionEnd::RuntimeStopped);
    }
}

/// A connection's background task and the state it shares with the client. The
/// task owns the connection but not the client: dropping this stops it.
pub(super) struct Session {
    shared: Arc<Shared>,
    unclaimed: async_channel::Receiver<IncomingMsg>,
    task: tokio::task::AbortHandle,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Session {
    pub(super) fn start(runtime: &tokio::runtime::Handle, link: Arc<Link>) -> Self {
        let (unclaimed_tx, unclaimed) = async_channel::bounded(UNCLAIMED_MAX);
        let shared = Arc::new(Shared {
            link,
            waiters: Mutex::new(Vec::new()),
            unclaimed: unclaimed_tx,
            end: watch::Sender::new(None),
        });
        let guard = EndOnDrop(Arc::clone(&shared));
        let task = runtime
            .spawn(async move {
                let shared = &guard.0;
                // No heartbeats before the logon response gives an interval.
                let (rate_tx, rate) = watch::channel(None);
                tokio::select! {
                    end = read(shared, rate_tx) => shared.finish_logged(end),
                    end = send_heartbeats(&shared.link, rate) => shared.finish_logged(end),
                    // A call failed to send or got no answer, and ended the
                    // session.
                    _ = ended(shared) => {}
                }
            })
            .abort_handle();
        Self {
            shared,
            unclaimed,
            task,
        }
    }

    pub(super) fn end(&self) -> Option<SessionEnd> {
        self.shared.end.borrow().clone()
    }

    pub(super) async fn ended(&self) -> SessionEnd {
        ended(&self.shared).await
    }

    fn end_error(&self) -> Error {
        let end = self
            .end()
            .expect("waiters and messages stop only after the end is set");
        match end {
            SessionEnd::Unresponsive(_) if !self.shared.link.is_logged_in() => {
                ConnectionError::NoAnswer.into()
            }
            end => ConnectionError::SessionEnded(end).into(),
        }
    }

    pub(super) async fn send(&self, msg: &ClientMsg<'_>) -> Result<(), Error> {
        if self.shared.end.borrow().is_some() {
            return Err(self.end_error());
        }
        if let Err(end) = send_in_time(&self.shared.link, msg).await {
            self.shared.finish_logged(end);
            return Err(self.end_error());
        }
        Ok(())
    }

    /// Send a call and wait for its answer. A call that gets none in time
    /// ends the session: with the connection still open, nothing else would
    /// tell that Steam is gone. The time starts over with every part of a
    /// large message that comes in: it can be the answer, or be in its way.
    pub(super) async fn exchange(
        &self,
        msg: &ClientMsg<'_>,
        expected: Expected,
    ) -> Result<IncomingMsg, Error> {
        let (tx, mut rx) = oneshot::channel();
        let progress = Arc::new(Notify::new());
        {
            let mut waiters = self.shared.waiters();
            if self.shared.end.borrow().is_none() {
                waiters.push(Waiter {
                    expected,
                    tx,
                    progress: Arc::clone(&progress),
                });
            }
        }
        self.send(msg).await?;

        let mut deadline = std::pin::pin!(tokio::time::sleep(CALL_TIMEOUT));
        loop {
            tokio::select! {
                biased;
                answer = &mut rx => return answer.map_err(|_| self.end_error()),
                () = progress.notified() => {
                    deadline.as_mut().reset(Instant::now() + CALL_TIMEOUT);
                }
                () = &mut deadline => {
                    let progress = self.shared.link.transport.last_progress();
                    if let Some(at) = progress.map(|at| at + CALL_TIMEOUT)
                        && at > Instant::now()
                    {
                        deadline.as_mut().reset(at);
                        continue;
                    }
                    self.shared
                        .finish_logged(SessionEnd::Unresponsive(CALL_TIMEOUT));
                    return Err(self.end_error());
                }
            }
        }
    }

    pub(super) async fn recv(&self) -> Result<IncomingMsg, Error> {
        self.unclaimed.recv().await.map_err(|_| self.end_error())
    }
}

/// A silent peer stops reading too, and then the connection takes nothing
/// more once its buffers are full.
async fn send_in_time(link: &Link, msg: &ClientMsg<'_>) -> Result<(), SessionEnd> {
    match tokio::time::timeout(CALL_TIMEOUT, link.send(msg)).await {
        Ok(sent) => sent.map_err(SessionEnd::lost),
        Err(_) => Err(SessionEnd::Unresponsive(CALL_TIMEOUT)),
    }
}

async fn ended(shared: &Shared) -> SessionEnd {
    let mut end = shared.end.subscribe();
    let end = end
        .wait_for(Option::is_some)
        .await
        .expect("the sender is borrowed for the whole wait");
    end.clone().expect("waited for Some")
}

/// Read the connection until the session ends.
async fn read(shared: &Shared, rate: watch::Sender<Option<Duration>>) -> SessionEnd {
    loop {
        let packet = match shared.link.recv().await {
            Ok(packet) => packet,
            Err(e) => return SessionEnd::lost(e),
        };
        // An unreadable message is skipped, as in SteamKit: ending the
        // session over it would end the next one over the same message.
        let messages = match super::unpack(&packet) {
            Ok(messages) => messages,
            Err(e) => {
                warn!("skipping an unreadable packet from Steam: {e}");
                continue;
            }
        };
        for msg in messages {
            match msg {
                Ok(msg) => {
                    if let Some(end) = receive(shared, &rate, msg) {
                        return end;
                    }
                }
                Err(e) => warn!("skipping an unreadable message from Steam: {e}"),
            }
        }
    }
}

/// Act on a session message, then pass every message on.
fn receive(
    shared: &Shared,
    rate: &watch::Sender<Option<Duration>>,
    msg: IncomingMsg,
) -> Option<SessionEnd> {
    let mut end = None;
    match msg.emsg {
        // Here and not in `login`, so a rate that follows in the same packet
        // is not overwritten.
        EMsg::CLIENT_LOG_ON_RESPONSE => {
            if let Some(resp) = shared.link.logged_on(&msg) {
                rate.send_replace(logon_heartbeat(&resp));
            }
        }
        EMsg::CLIENT_SET_HEARTBEAT_RATE => match new_heartbeat_rate(&msg) {
            Some(new) => {
                debug!("Steam set the heartbeat interval to {}s", new.as_secs());
                rate.send_if_modified(|current| current.replace(new) != Some(new));
            }
            None => warn!(
                "ignoring a heartbeat rate this client cannot read: protobuf={} body={:02x?}",
                msg.is_protobuf, msg.body
            ),
        },
        EMsg::CLIENT_LOGGED_OFF => end = Some(SessionEnd::from_logged_off(&msg)),
        _ => {}
    }
    shared.deliver(msg);
    end
}

/// Send a heartbeat after every interval, starting over when it changes, as
/// SteamKit does.
async fn send_heartbeats(link: &Link, mut rate: watch::Receiver<Option<Duration>>) -> SessionEnd {
    loop {
        let interval = *rate.borrow_and_update();
        let elapsed = async {
            match interval {
                Some(interval) => tokio::time::sleep(interval).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = rate.changed() => {
                if changed.is_err() {
                    // The reader is gone, and the session ends with it.
                    std::future::pending::<()>().await;
                }
            }
            () = elapsed => {
                let heartbeat = link.message(EMsg::CLIENT_HEART_BEAT, &[]);
                if let Err(end) = send_in_time(link, &heartbeat).await {
                    return end;
                }
            }
        }
    }
}

/// The interval a logon response asks for. SteamKit uses the out of game
/// value, and this client never reports a running game. The other value
/// comes from Steam too, so it is better than no heartbeats when the first
/// one is missing.
fn logon_heartbeat(resp: &generated::CMsgClientLogonResponse) -> Option<Duration> {
    let interval = [
        resp.legacy_out_of_game_heartbeat_seconds,
        resp.heartbeat_seconds,
    ]
    .into_iter()
    .flatten()
    .find_map(seconds);
    if interval.is_none() {
        warn!("Steam gave no heartbeat interval; sending no heartbeats until it sets one");
    }
    interval
}

/// `ClientSetHeartbeatRate` has no protobuf definition. It is read as the
/// struct form of the logon response: the out of game seconds come first.
fn new_heartbeat_rate(msg: &IncomingMsg) -> Option<Duration> {
    if msg.is_protobuf {
        return None;
    }
    leading_i32(&msg.body).and_then(seconds)
}

fn seconds(value: i32) -> Option<Duration> {
    let value = u64::try_from(value).ok()?;
    (value > 0).then(|| Duration::from_secs(value))
}

fn leading_i32(body: &[u8]) -> Option<i32> {
    body.first_chunk().map(|bytes| i32::from_le_bytes(*bytes))
}
