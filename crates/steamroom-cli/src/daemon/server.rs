//! Daemon-side state, worker loop, and connection task. Decoupled from
//! socket I/O so the queue and dispatch logic can be unit-tested with
//! plain method calls.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::broadcast;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How long a graceful `daemon stop` waits for the active job before
/// signalling the job's cancel token. Matches the spec's documented
/// behavior so a runaway job can't pin the daemon indefinitely.
const GRACEFUL_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

use crate::daemon::proto::Event;
use crate::daemon::proto::JobId;
use crate::daemon::proto::JobKind;
use crate::daemon::proto::JobRecord;
use crate::daemon::proto::ProgressUpdate;
use crate::daemon::proto::Request;
use crate::daemon::proto::StatusSnapshot;

/// One unit of work waiting to run. The `request` carries the parameters;
/// `priority` is also reflected here so the queue can rebalance on
/// `TogglePriority` without re-reading the Request.
pub struct QueuedJob {
    pub job_id: JobId,
    pub kind: JobKind,
    pub request: Request,
    pub priority: bool,
    pub submitted_at: u64,
    pub cancel: CancellationToken,
    pub args_summary: String,
}

pub struct RunningJob {
    pub record: JobRecord,
    pub cancel: CancellationToken,
}

/// How a job ended: its exit status and, unless it succeeded, why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobOutcome {
    pub exit_code: i32,
    pub error: Option<String>,
}

impl JobOutcome {
    const SUCCESS: Self = Self {
        exit_code: 0,
        error: None,
    };

    fn failed(exit_code: i32, error: impl std::fmt::Display) -> Self {
        Self {
            exit_code,
            error: Some(error.to_string()),
        }
    }

    fn cancelled() -> Self {
        Self::failed(130, crate::errors::CliError::Cancelled)
    }

    /// The job never got to its own end: 130, as for a cancelled job.
    fn daemon_stopped() -> Self {
        Self::failed(130, "the daemon stopped before the job finished")
    }
}

pub struct DaemonState {
    pub queue: Mutex<VecDeque<QueuedJob>>,
    pub active: Mutex<Option<RunningJob>>,
    pub recent: Mutex<RingBuffer<JobRecord>>,
    /// Outcomes of the jobs that failed without running. `recent` is bounded,
    /// so a long queue would evict the ones attached clients still wait for.
    not_run: Mutex<HashMap<JobId, JobOutcome>>,
    /// Per-job event history for `attach <id>` to a finished job. The
    /// collector task (spawned in `serve_resumed`) populates this from
    /// the broadcast channel; the Attach handler dumps it before
    /// EndOfStream. Bounded per-job and across jobs so a runaway
    /// process can't OOM the daemon.
    pub replay: Mutex<ReplayBuffer>,
    pub events: broadcast::Sender<Event>,
    pub next_job_id: AtomicU64,
    /// Set when Stop is received. The accept loop and worker_loop check
    /// this to refuse new jobs and exit when idle. Active connections
    /// keep streaming until their job completes.
    pub accepting: CancellationToken,
    /// Set for a hard stop (force=true) or when the queue drains after a
    /// graceful stop. Signals all subscribers and the accept loop to exit.
    pub shutdown: CancellationToken,
    pub started_at: u64,
    pub daemon_pid: u32,
    pub account: Option<String>,
    pub queue_notify: tokio::sync::Notify,
}

impl DaemonState {
    pub fn new(account: Option<String>, daemon_pid: u32, started_at: u64) -> Arc<Self> {
        // Channel depth: enough to buffer one chunky download's worth of
        // progress events between worker emit and subscriber drain. Lag
        // is tolerated; clients reading slower than the worker writes
        // see `broadcast::error::RecvError::Lagged` and skip ahead.
        let (events, _) = broadcast::channel(512);
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            active: Mutex::new(None),
            recent: Mutex::new(RingBuffer::new(32)),
            not_run: Mutex::new(HashMap::new()),
            replay: Mutex::new(ReplayBuffer::new(32, 200)),
            events,
            next_job_id: AtomicU64::new(1),
            accepting: CancellationToken::new(),
            shutdown: CancellationToken::new(),
            started_at,
            daemon_pid,
            account,
            queue_notify: tokio::sync::Notify::new(),
        })
    }

    pub fn allocate_job_id(&self) -> JobId {
        JobId(self.next_job_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Insert a job. Priority items sit at the boundary between existing
    /// priority items and non-priority items; non-priority items append.
    /// Returns the queue position the caller should report: 0 if it will
    /// run next (queue empty and no active), 1+ otherwise. The "active"
    /// job is NOT counted because it is already running.
    pub async fn enqueue(&self, job: QueuedJob) -> Result<u32, NotAccepting> {
        let mut q = self.queue.lock().await;
        // Checked under the queue lock: `stop_accepting_and_drain` cancels
        // `accepting` under the same lock, so a job is either drained with
        // the rest or refused here, never left in a queue nobody runs.
        if self.accepting.is_cancelled() {
            return Err(NotAccepting);
        }
        let position = if job.priority {
            let boundary = q.iter().take_while(|j| j.priority).count();
            q.insert(boundary, job);
            boundary as u32
        } else {
            let pos = q.len() as u32;
            q.push_back(job);
            pos
        };
        self.queue_notify.notify_one();
        let snap = self.snapshot_inner(&q, None).await;
        let _ = self.events.send(Event::QueueChanged { snapshot: snap });
        Ok(position)
    }

    /// Refuse new jobs and take the queued ones, in one step.
    async fn stop_accepting_and_drain(&self) -> Vec<QueuedJob> {
        let mut q = self.queue.lock().await;
        self.accepting.cancel();
        q.drain(..).collect()
    }

    pub async fn toggle_priority(&self, job_id: JobId) -> Result<(), JobNotFound> {
        let mut q = self.queue.lock().await;
        let Some(idx) = q.iter().position(|j| j.job_id == job_id) else {
            return Err(JobNotFound);
        };
        let mut job = q.remove(idx).expect("index just found");
        job.priority = !job.priority;
        if job.priority {
            let boundary = q.iter().take_while(|j| j.priority).count();
            q.insert(boundary, job);
        } else {
            q.push_back(job);
        }
        let snap = self.snapshot_inner(&q, None).await;
        let _ = self.events.send(Event::QueueChanged { snapshot: snap });
        Ok(())
    }

    pub async fn cancel(&self, job_id: JobId) -> Result<(), JobNotFound> {
        // Pull the active job's cancel token under a scoped guard so the
        // active lock is released before we take the queue lock.
        let active_token = {
            let guard = self.active.lock().await;
            guard
                .as_ref()
                .and_then(|r| (r.record.job_id == job_id).then(|| r.cancel.clone()))
        };
        if let Some(token) = active_token {
            token.cancel();
            return Ok(());
        }
        // Not active; try queued.
        let mut q = self.queue.lock().await;
        let Some(idx) = q.iter().position(|j| j.job_id == job_id) else {
            return Err(JobNotFound);
        };
        let removed = q.remove(idx).expect("index just found");
        let _ = self.events.send(Event::JobFinished {
            job_id: removed.job_id,
            exit_code: 130,
        });
        let snap = self.snapshot_inner(&q, None).await;
        let _ = self.events.send(Event::QueueChanged { snapshot: snap });
        Ok(())
    }

    async fn snapshot_inner(
        &self,
        queue: &VecDeque<QueuedJob>,
        active_override: Option<&RunningJob>,
    ) -> StatusSnapshot {
        let active = match active_override {
            Some(r) => Some(r.record.clone()),
            None => self.active.lock().await.as_ref().map(|r| r.record.clone()),
        };
        StatusSnapshot {
            daemon_pid: self.daemon_pid,
            daemon_started_at: self.started_at,
            account: self.account.clone(),
            active,
            queue: queue.iter().map(job_record_for_queued).collect(),
            recent: self.recent.lock().await.iter().cloned().collect(),
        }
    }

    pub async fn snapshot(&self) -> StatusSnapshot {
        let q = self.queue.lock().await;
        self.snapshot_inner(&q, None).await
    }

    /// Snapshot + broadcast on the events channel. Called whenever the
    /// queue, active job, or recent ring changes so Subscribe stream
    /// clients (the TUI, daemon status) refresh without re-polling.
    pub async fn broadcast_snapshot(&self) {
        let snap = self.snapshot().await;
        let _ = self.events.send(Event::QueueChanged { snapshot: snap });
    }

    /// How a recently finished job ended.
    pub async fn recent_outcome(&self, job_id: JobId) -> Option<JobOutcome> {
        let recent = self
            .recent
            .lock()
            .await
            .iter()
            .find(|r| r.job_id == job_id)
            .and_then(|r| {
                Some(JobOutcome {
                    exit_code: r.exit_code?,
                    error: r.error.clone(),
                })
            });
        match recent {
            Some(outcome) => Some(outcome),
            None => self.not_run.lock().await.get(&job_id).cloned(),
        }
    }
}

fn job_record_for_queued(j: &QueuedJob) -> JobRecord {
    JobRecord {
        job_id: j.job_id,
        kind: j.kind,
        args_summary: j.args_summary.clone(),
        priority: j.priority,
        submitted_at: j.submitted_at,
        started_at: None,
        finished_at: None,
        exit_code: None,
        error: None,
        progress: None,
    }
}

#[derive(Debug)]
pub struct JobNotFound;

pub struct RingBuffer<T> {
    cap: usize,
    items: VecDeque<T>,
}

impl<T> RingBuffer<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            items: VecDeque::with_capacity(cap),
        }
    }
    pub fn push(&mut self, v: T) {
        if self.items.len() == self.cap {
            self.items.pop_front();
        }
        self.items.push_back(v);
    }
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }
}

/// Per-job ring of `Event`s used to replay history when `daemon attach`
/// targets a finished or in-flight job. Bounded both in jobs tracked
/// (oldest job dropped when full) and in events per job (oldest event
/// per job dropped when full).
pub struct ReplayBuffer {
    entries: VecDeque<(JobId, VecDeque<Event>)>,
    cap_jobs: usize,
    cap_per_job: usize,
}

impl ReplayBuffer {
    pub fn new(cap_jobs: usize, cap_per_job: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(cap_jobs),
            cap_jobs,
            cap_per_job,
        }
    }

    /// Begin a new job's history. Drops the oldest tracked job if at
    /// capacity. Idempotent for repeated JobStarted events on the same
    /// id (which shouldn't happen but we tolerate it).
    pub fn start_job(&mut self, job_id: JobId) {
        if self.entries.iter().any(|(id, _)| *id == job_id) {
            return;
        }
        if self.entries.len() >= self.cap_jobs {
            self.entries.pop_front();
        }
        self.entries
            .push_back((job_id, VecDeque::with_capacity(64)));
    }

    /// Append an event to the named job's ring. Silently ignored if
    /// the job's entry has been evicted.
    pub fn append(&mut self, job_id: JobId, ev: Event) {
        if let Some((_, evs)) = self.entries.iter_mut().rev().find(|(id, _)| *id == job_id) {
            if evs.len() >= self.cap_per_job {
                evs.pop_front();
            }
            evs.push_back(ev);
        }
    }

    pub fn events_for(&self, job_id: JobId) -> Option<Vec<Event>> {
        self.entries
            .iter()
            .rev()
            .find(|(id, _)| *id == job_id)
            .map(|(_, evs)| evs.iter().cloned().collect())
    }
}

/// Long-running task: subscribes to the broadcast channel and routes
/// every per-job event into the replay buffer. Spawn via
/// `spawn_replay_collector` so the subscribe happens synchronously and
/// no events are missed before the task is scheduled.
async fn replay_collector_loop(state: Arc<DaemonState>, mut rx: broadcast::Receiver<Event>) {
    loop {
        match rx.recv().await {
            Ok(ev) => {
                if let Some(job_id) = ev.job_id() {
                    let mut replay = state.replay.lock().await;
                    if matches!(&ev, Event::JobStarted { .. }) {
                        replay.start_job(job_id);
                    }
                    replay.append(job_id, ev);
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Spawn the replay collector. The broadcast subscription is created
/// synchronously before the task is spawned, so events emitted between
/// the call to this function and the spawned task's first poll are not
/// lost.
pub fn spawn_replay_collector(state: Arc<DaemonState>) -> tokio::task::JoinHandle<()> {
    let rx = state.events.subscribe();
    tokio::spawn(replay_collector_loop(state, rx))
}

use crate::sink::JobSink;
use steamroom::client::LoggedIn;
use steamroom::client::SteamClient;

/// Daemon-side JobSink that translates every call into an Event and
/// broadcasts it. Cheap to construct per job.
pub struct BroadcastSink {
    pub job_id: JobId,
    pub events: broadcast::Sender<Event>,
}

impl JobSink for BroadcastSink {
    fn stdout_line(&self, line: &str) {
        let _ = self.events.send(Event::Stdout {
            job_id: self.job_id,
            line: line.to_string(),
        });
    }
    fn progress(&self, update: ProgressUpdate) {
        let _ = self.events.send(Event::Progress {
            job_id: self.job_id,
            update,
        });
    }
}

async fn wait_for_next_job(state: &DaemonState) -> Option<QueuedJob> {
    loop {
        if state.shutdown.is_cancelled() {
            return None;
        }
        {
            let mut q = state.queue.lock().await;
            if let Some(job) = q.pop_front() {
                return Some(job);
            }
            if state.accepting.is_cancelled() {
                // Graceful Stop: queue empty, no more work coming.
                return None;
            }
        }
        tokio::select! {
            _ = state.queue_notify.notified() => {}
            _ = state.shutdown.cancelled() => return None,
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        // Zero on error is acceptable: timestamps are advisory for display.
        .unwrap_or(0)
}

/// Authentication selected when the daemon starts. The mode and account
/// remain fixed across reconnects.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "method")]
pub enum DaemonAuth {
    Anonymous,
    SavedToken { account_name: String },
    SteamToken { account_name: String },
}

impl DaemonAuth {
    pub fn account_name(&self) -> Option<&str> {
        match self {
            Self::Anonymous => None,
            Self::SavedToken { account_name } | Self::SteamToken { account_name } => {
                Some(account_name)
            }
        }
    }
}

pub async fn daemon_login(
    daemon_auth: &DaemonAuth,
) -> Result<SteamClient<LoggedIn>, crate::errors::CliError> {
    use crate::cli::AuthOptions;

    if matches!(daemon_auth, DaemonAuth::Anonymous) {
        return Ok(steamroom_client::login::LoginBuilder::new()
            .device_name("steamroom")
            .anonymous()
            .login()
            .await?);
    }

    let auth = match daemon_auth {
        DaemonAuth::Anonymous => unreachable!("anonymous login returned above"),
        DaemonAuth::SavedToken { account_name } => AuthOptions {
            username: Some(account_name.clone()),
            password: None,
            qr: false,
            use_steam_token: false,
            remember_password: false,
            device_name: None,
        },
        DaemonAuth::SteamToken { account_name } => AuthOptions {
            username: Some(account_name.clone()),
            password: None,
            qr: false,
            use_steam_token: true,
            remember_password: false,
            device_name: None,
        },
    };
    crate::commands::shared::connect_and_login(&auth, None).await
}

/// How the worker loop ended.
#[derive(Debug)]
pub enum WorkerExit {
    /// The queue drained after a stop, or the daemon shut down.
    Drained,
    /// Steam refused the daemon's login. Retrying cannot help, so the
    /// daemon fails the remaining jobs and exits with the error's status.
    LoginRefused(crate::errors::CliError),
}

/// First wait before the login that follows a failed one; doubled per
/// failure up to `LOGIN_RETRY_MAX`. See [`LoginBackoff`] for what fails.
const LOGIN_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(30);
const LOGIN_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long a session has to stay up to prove that logging in works. As long
/// as the longest wait: sessions that all last this long need no more logins
/// than the backoff allows at its slowest.
const SESSION_PROVEN_AFTER: std::time::Duration = LOGIN_RETRY_MAX;

/// Keeps logins apart for as long as they do not lead to a working session.
/// A login fails when it returns an error other than a refusal (network,
/// Steam unavailable), and also when its session ends before it proved
/// itself. It lives as long as the worker, so Steam accepting and then
/// ending every session does not cost one login per queued job.
struct LoginBackoff {
    next_wait: std::time::Duration,
    not_before: Option<Instant>,
}

impl LoginBackoff {
    fn new() -> Self {
        Self {
            next_wait: LOGIN_RETRY_FIRST,
            not_before: None,
        }
    }

    /// Record a failure at `at` and return the wait it causes.
    fn failed(&mut self, at: Instant) -> std::time::Duration {
        let wait = self.next_wait;
        self.not_before = Some(at + wait);
        self.next_wait = (wait * 2).min(LOGIN_RETRY_MAX);
        wait
    }

    fn session_ended(&mut self, session: &DaemonSession) {
        let ended = session.ended.unwrap_or_else(Instant::now);
        let answered = session.client.answered_calls() > session.answered_by_login;
        if answered && ended.duration_since(session.opened) >= SESSION_PROVEN_AFTER {
            *self = Self::new();
        } else {
            self.failed(ended);
        }
    }

    /// How long the next login has to wait.
    fn remaining(&self) -> std::time::Duration {
        self.not_before
            .map(|at| at.saturating_duration_since(Instant::now()))
            // No failure, no wait.
            .unwrap_or_default()
    }
}

/// The daemon's logged-in client, with what [`LoginBackoff`] needs to judge
/// its session.
struct DaemonSession {
    client: SteamClient<LoggedIn>,
    opened: Instant,
    answered_by_login: u64,
    /// When the session ended, if a job was running then.
    ended: Option<Instant>,
}

impl DaemonSession {
    fn new(client: SteamClient<LoggedIn>) -> Self {
        Self {
            opened: Instant::now(),
            answered_by_login: client.answered_calls(),
            ended: None,
            client,
        }
    }

    /// Run a job, noting when the session ends meanwhile: a long download
    /// goes on without it.
    async fn run<T>(&mut self, job: impl Future<Output = T>) -> T {
        let Self { client, ended, .. } = self;
        let mut job = std::pin::pin!(job);
        let mut closed = std::pin::pin!(client.closed());
        loop {
            tokio::select! {
                biased;
                _ = &mut closed, if ended.is_none() => *ended = Some(Instant::now()),
                result = &mut job => return result,
            }
        }
    }
}

/// Why `login_until_refused` gave up.
#[derive(Debug)]
enum LoginStop {
    Refused(crate::errors::CliError),
    Cancelled,
}

/// Log in when `backoff` allows it, retrying failures other than a refusal,
/// so a lost connection keeps the job instead of failing it, and a refused
/// token is tried exactly once.
async fn login_until_refused<T, Login, LoginFut>(
    mut login: Login,
    backoff: &mut LoginBackoff,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<T, LoginStop>
where
    Login: FnMut() -> LoginFut,
    LoginFut: Future<Output = Result<T, crate::errors::CliError>>,
{
    let wait = backoff.remaining();
    if !wait.is_zero() {
        tracing::warn!(
            "the last Steam login did not last; logging in again in {}s",
            wait.as_secs()
        );
    }
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LoginStop::Cancelled),
            () = shutdown.cancelled() => return Err(LoginStop::Cancelled),
            () = tokio::time::sleep(backoff.remaining()) => {}
        }
        match login().await {
            Ok(client) => return Ok(client),
            Err(e) if e.is_login_refused() => return Err(LoginStop::Refused(e)),
            Err(e) => {
                let wait = backoff.failed(Instant::now());
                tracing::warn!("login failed: {e}; retrying in {}s", wait.as_secs());
            }
        }
    }
}

/// Record the active job as finished.
async fn finish_active_job(state: &DaemonState, record: JobRecord, outcome: JobOutcome) {
    let JobOutcome { exit_code, error } = outcome;
    let job_id = record.job_id;
    *state.active.lock().await = None;
    let mut finished = record;
    finished.finished_at = Some(unix_now());
    finished.exit_code = Some(exit_code);
    finished.error = error;
    state.recent.lock().await.push(finished);
    let _ = state.events.send(Event::JobFinished { job_id, exit_code });
    state.broadcast_snapshot().await;
}

/// The daemon is stopping and takes no new jobs.
#[derive(Debug, PartialEq, Eq)]
pub struct NotAccepting;

/// The span every log line about a job is emitted in. It puts the job id in
/// the daemon log and sends the line to the clients attached to the job.
fn job_span(job_id: JobId) -> tracing::Span {
    tracing::info_span!("job", job_id = job_id.0)
}

/// Refuse new jobs and fail every queued one with `outcome` without
/// running it.
async fn fail_queued_jobs(state: &DaemonState, outcome: &JobOutcome) {
    let queued = state.stop_accepting_and_drain().await;
    let now = unix_now();
    let exit_code = outcome.exit_code;
    for job in queued {
        job_span(job.job_id).in_scope(|| {
            tracing::error!(
                "job not run: {}",
                outcome.error.as_deref().unwrap_or("no reason recorded")
            );
        });
        state
            .not_run
            .lock()
            .await
            .insert(job.job_id, outcome.clone());
        state.recent.lock().await.push(JobRecord {
            job_id: job.job_id,
            kind: job.kind,
            args_summary: job.args_summary,
            priority: job.priority,
            submitted_at: job.submitted_at,
            started_at: None,
            finished_at: Some(now),
            exit_code: Some(exit_code),
            error: outcome.error.clone(),
            progress: None,
        });
        let _ = state.events.send(Event::JobFinished {
            job_id: job.job_id,
            exit_code,
        });
    }
    state.broadcast_snapshot().await;
}

/// Fail the jobs a stopping daemon leaves behind: the one its worker was
/// running and the queued ones. Call it once the worker is gone.
pub async fn fail_unfinished_jobs(state: &DaemonState) {
    let outcome = JobOutcome::daemon_stopped();
    let interrupted = state.active.lock().await.take();
    if let Some(running) = interrupted {
        job_span(running.record.job_id)
            .in_scope(|| tracing::error!("job failed: the daemon stopped before it finished"));
        finish_active_job(state, running.record, outcome.clone()).await;
    }
    fail_queued_jobs(state, &outcome).await;
}

/// Why a job did not succeed.
enum JobFailure {
    Failed(crate::errors::CliError),
    /// Steam refused the login the job needed.
    LoginRefused(crate::errors::CliError),
}

impl From<LoginStop> for JobFailure {
    fn from(stop: LoginStop) -> Self {
        match stop {
            LoginStop::Refused(e) => Self::LoginRefused(e),
            LoginStop::Cancelled => Self::Failed(crate::errors::CliError::Cancelled),
        }
    }
}

/// Waits for the end of `session`, and forever without one.
async fn session_closed(session: Option<&DaemonSession>) {
    match session {
        Some(session) => drop(session.client.closed().await),
        None => std::future::pending().await,
    }
}

/// Single-job worker loop. Holds the SteamClient lazily: it is acquired
/// on the first job that needs it and recreated with the daemon's fixed
/// authentication mode after its session ended.
pub async fn worker_loop(
    state: Arc<DaemonState>,
    initial_client: Option<SteamClient<LoggedIn>>,
    daemon_auth: DaemonAuth,
) -> WorkerExit {
    worker_loop_with_login(state, initial_client, || daemon_login(&daemon_auth)).await
}

/// [`worker_loop`] with the login as a parameter, so tests can run it
/// against a fake Steam.
pub async fn worker_loop_with_login<Login, LoginFut>(
    state: Arc<DaemonState>,
    initial_client: Option<SteamClient<LoggedIn>>,
    mut login: Login,
) -> WorkerExit
where
    Login: FnMut() -> LoginFut,
    LoginFut: Future<Output = Result<SteamClient<LoggedIn>, crate::errors::CliError>>,
{
    use tracing::Instrument;

    let mut session = initial_client.map(DaemonSession::new);
    let mut backoff = LoginBackoff::new();
    loop {
        let next = tokio::select! {
            // A dead session goes first, so a job that is ready too does not
            // start on it.
            biased;
            () = session_closed(session.as_ref()) => {
                // The client library has logged why. An idle daemon does not
                // log in again before it has something to do.
                tracing::info!("no Steam session; the next job logs in again");
                if let Some(ended) = session.take() {
                    backoff.session_ended(&ended);
                }
                continue;
            }
            next = wait_for_next_job(&state) => next,
        };
        let Some(job) = next else { break };
        let job_id = job.job_id;
        let record = JobRecord {
            job_id,
            kind: job.kind,
            args_summary: job.args_summary.clone(),
            priority: job.priority,
            submitted_at: job.submitted_at,
            started_at: Some(unix_now()),
            finished_at: None,
            exit_code: None,
            error: None,
            progress: None,
        };
        {
            let mut active = state.active.lock().await;
            *active = Some(RunningJob {
                record: record.clone(),
                cancel: job.cancel.clone(),
            });
        }
        let _ = state.events.send(Event::JobStarted {
            job_id,
            kind: job.kind,
            args_summary: job.args_summary.clone(),
        });
        // The job has moved from the queue to active. Subscribe streams
        // (TUI, status monitors) need a fresh snapshot to drop the queue
        // entry; QueueChanged is the only event they treat as
        // queue/active state-of-the-world.
        state.broadcast_snapshot().await;

        let span = job_span(job_id);
        let result = run_job(&state, job, &mut session, &mut backoff, &mut login)
            .instrument(span.clone())
            .await;
        // Logged before JobFinished is sent, which ends an attached stream.
        let outcome = span.in_scope(|| match &result {
            Ok(()) => JobOutcome::SUCCESS,
            Err(JobFailure::Failed(crate::errors::CliError::Cancelled)) => {
                tracing::info!("job cancelled");
                JobOutcome::cancelled()
            }
            Err(JobFailure::Failed(e)) => {
                tracing::error!("job failed: {e}");
                JobOutcome::failed(1, e)
            }
            Err(JobFailure::LoginRefused(e)) => {
                tracing::error!("job failed: login refused, stopping the daemon: {e}");
                JobOutcome::failed(e.exit_code(), e)
            }
        });
        finish_active_job(&state, record, outcome.clone()).await;
        if let Err(JobFailure::LoginRefused(e)) = result {
            // Kept outside the bounded `recent`, which the queue can flush.
            state.not_run.lock().await.insert(job_id, outcome.clone());
            fail_queued_jobs(&state, &outcome).await;
            return WorkerExit::LoginRefused(e);
        }
    }
    // If we got here because accepting was cancelled and the queue is empty,
    // signal full shutdown so the accept loop and any Subscribe streams wind down.
    if state.accepting.is_cancelled() {
        state.shutdown.cancel();
    }
    WorkerExit::Drained
}

/// Run one job on the daemon's session, logging in first when there is none.
/// A job that needs no session neither waits for one nor costs a login.
///
/// A session can be dead before anything has noticed. A job that finds out,
/// before Steam answered any of its calls, has done nothing yet: it runs
/// once more on a new session. Jobs only read from Steam, so this holds for
/// a call that got no answer in time too. A job Steam did answer is not
/// repeated.
async fn run_job<Login, LoginFut>(
    state: &DaemonState,
    mut job: QueuedJob,
    session: &mut Option<DaemonSession>,
    backoff: &mut LoginBackoff,
    login: &mut Login,
) -> Result<(), JobFailure>
where
    Login: FnMut() -> LoginFut,
    LoginFut: Future<Output = Result<SteamClient<LoggedIn>, crate::errors::CliError>>,
{
    let sink: Arc<dyn JobSink> = Arc::new(BroadcastSink {
        job_id: job.job_id,
        events: state.events.clone(),
    });

    job.request = match job.request {
        Request::LocalInfo { args, .. } => {
            let work = crate::commands::local_info::run_local_info(args.into(), sink, job.cancel);
            return catch_panic(work).await.map_err(JobFailure::Failed);
        }
        Request::Files { args, .. } if args.manifest_file.is_some() => {
            let work = crate::commands::files::run_files(args.into(), None, sink, job.cancel);
            return catch_panic(work).await.map_err(JobFailure::Failed);
        }
        request => request,
    };

    if let Some(mut open) = session.take() {
        let answered = open.client.answered_calls();
        let work = dispatch(
            job.request.clone(),
            open.client.clone(),
            sink.clone(),
            job.cancel.clone(),
        );
        let result = open.run(catch_panic(work)).await;
        match result {
            Err(e) if e.is_session_ended() && open.client.answered_calls() == answered => {
                tracing::warn!("{e} before the job did anything; retrying it on a new session");
                backoff.session_ended(&open);
            }
            result => {
                *session = Some(open);
                return result.map_err(JobFailure::Failed);
            }
        }
        // `open` is dropped here, which closes the old connection before the
        // new login.
    }

    let client = login_until_refused(login, backoff, &job.cancel, &state.shutdown).await?;
    let work = dispatch(job.request, client.clone(), sink, job.cancel);
    session
        .insert(DaemonSession::new(client))
        .run(catch_panic(work))
        .await
        .map_err(JobFailure::Failed)
}

/// Run a job, with a panic turned into an error.
async fn catch_panic(
    job: impl Future<Output = Result<(), crate::errors::CliError>>,
) -> Result<(), crate::errors::CliError> {
    use futures::future::FutureExt;

    std::panic::AssertUnwindSafe(job)
        .catch_unwind()
        .await
        .unwrap_or_else(|payload| {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                s
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.as_str()
            } else {
                "(non-string panic payload)"
            };
            Err(crate::errors::CliError::JobPanicked(msg.to_string()))
        })
}

/// Run a job that needs a session.
async fn dispatch(
    req: Request,
    client: SteamClient<LoggedIn>,
    sink: Arc<dyn JobSink>,
    cancel: CancellationToken,
) -> Result<(), crate::errors::CliError> {
    use crate::commands;
    match req {
        Request::Download { args, .. } => {
            // show_progress=false: progress flows via sink.progress, not indicatif.
            commands::download::run_download(args.into(), client, sink, cancel, false).await
        }
        Request::Info { args, .. } => {
            commands::info::run_info(args.into(), client, sink, cancel).await
        }
        Request::Files { args, .. } => {
            commands::files::run_files(args.into(), Some(client), sink, cancel).await
        }
        Request::Manifests { args, .. } => {
            commands::manifests::run_manifests(args.into(), client, sink, cancel).await
        }
        Request::Diff { args, .. } => {
            commands::diff::run_diff(args.into(), client, sink, cancel).await
        }
        Request::Packages { args, .. } => {
            commands::packages::run_packages(args.into(), client, sink, cancel).await
        }
        Request::SaveManifest { args, .. } => {
            commands::save_manifest::run_save_manifest(args.into(), client, sink, cancel).await
        }
        Request::Workshop { args, .. } => {
            // show_progress=false: progress flows via sink.progress, not indicatif.
            commands::workshop::run_workshop(args.into(), client, sink, cancel, false).await
        }
        Request::LocalInfo { .. } => {
            unreachable!("run_job runs jobs that need no session itself");
        }
        Request::Status
        | Request::Subscribe
        | Request::Attach { .. }
        | Request::Cancel { .. }
        | Request::TogglePriority { .. }
        | Request::Stop { .. } => {
            // Control variants are handled by handle_connection (T14), not dispatched as jobs.
            unreachable!("control variants do not produce jobs");
        }
    }
}

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use crate::daemon::framing::read_frame;
use crate::daemon::framing::write_frame;
use crate::daemon::proto::ErrorKind;
use crate::daemon::proto::Frame;
use crate::daemon::proto::Response;

/// Handle a single client connection. Reads exactly one Request, then
/// either replies with a single Response and closes (control RPCs), or
/// streams Events filtered by job id (job submissions, Subscribe, Attach)
/// until terminated by JobFinished or a shutdown signal.
pub async fn handle_connection<S>(state: Arc<DaemonState>, mut stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let req = match read_frame(&mut stream).await {
        Ok(Frame::Request(r)) => r,
        Ok(other) => {
            let _ = write_frame(
                &mut stream,
                &Frame::Response(Response::Error {
                    kind: ErrorKind::InvalidRequest,
                    message: format!("expected Request, got {other:?}"),
                }),
            )
            .await;
            return;
        }
        Err(e) => {
            let _ = write_frame(
                &mut stream,
                &Frame::Response(Response::Error {
                    kind: ErrorKind::InvalidRequest,
                    message: e.to_string(),
                }),
            )
            .await;
            return;
        }
    };

    match req {
        Request::Status => {
            let snap = state.snapshot().await;
            let _ = write_frame(&mut stream, &Frame::Response(Response::Status(snap))).await;
        }
        Request::Stop { force } => {
            state.accepting.cancel(); // refuse new submissions
            state.queue_notify.notify_one(); // unstick worker if idle
            if force {
                // Hard stop: cancel active job and tell all subscribers.
                if let Some(running) = state.active.lock().await.as_ref() {
                    running.cancel.cancel();
                }
                state.shutdown.cancel();
            } else {
                // Graceful: do NOT signal `shutdown` here. The
                // worker_loop will set shutdown once active is None AND
                // queue is empty. Spawn a grace-timer task that cancels
                // the active job (whichever job is active at that
                // moment) after 30s so a 6-hour download can't pin the
                // daemon forever.
                let state = state.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(GRACEFUL_STOP_GRACE).await;
                    if state.shutdown.is_cancelled() {
                        // Already fully shut down (queue drained); nothing to do.
                        return;
                    }
                    if let Some(running) = state.active.lock().await.as_ref() {
                        job_span(running.record.job_id).in_scope(|| {
                            tracing::warn!(
                                "graceful stop grace ({}s) elapsed; cancelling active job",
                                GRACEFUL_STOP_GRACE.as_secs()
                            );
                        });
                        running.cancel.cancel();
                    }
                });
            }
            let _ = write_frame(&mut stream, &Frame::Response(Response::Stopping)).await;
        }
        Request::Cancel { job_id } => {
            let resp = match state.cancel(job_id).await {
                Ok(()) => Response::Ack,
                Err(_) => Response::Error {
                    kind: ErrorKind::JobNotFound,
                    message: format!("{job_id}"),
                },
            };
            let _ = write_frame(&mut stream, &Frame::Response(resp)).await;
        }
        Request::TogglePriority { job_id } => {
            let resp = match state.toggle_priority(job_id).await {
                Ok(()) => Response::Ack,
                Err(_) => Response::Error {
                    kind: ErrorKind::JobNotFound,
                    message: format!("{job_id}"),
                },
            };
            let _ = write_frame(&mut stream, &Frame::Response(resp)).await;
        }
        Request::Subscribe => {
            let rx = state.events.subscribe();
            stream_events(state.clone(), &mut stream, None, rx).await;
        }
        Request::Attach { job_id } => {
            let active_match = state
                .active
                .lock()
                .await
                .as_ref()
                .map(|r| r.record.job_id == job_id)
                .unwrap_or(false);
            let queued = state.queue.lock().await.iter().any(|j| j.job_id == job_id);

            if !active_match && !queued {
                // Either finished or never existed. If finished, replay
                // the buffered events before EndOfStream so the user
                // sees stdout/log/progress, not just an exit code.
                if let Some(outcome) = state.recent_outcome(job_id).await {
                    let events = state.replay.lock().await.events_for(job_id);
                    if let Some(events) = events {
                        for ev in events {
                            if write_frame(&mut stream, &Frame::Event(ev)).await.is_err() {
                                return;
                            }
                        }
                    }
                    write_end(&mut stream, outcome).await;
                } else {
                    let _ = write_frame(
                        &mut stream,
                        &Frame::Response(Response::Error {
                            kind: ErrorKind::JobNotFound,
                            message: format!("{job_id}"),
                        }),
                    )
                    .await;
                }
                return;
            }
            // In-flight: replay everything we have so the user sees what
            // happened before they attached, then continue live.
            let replayed = state.replay.lock().await.events_for(job_id);
            if let Some(events) = replayed {
                for ev in events {
                    if write_frame(&mut stream, &Frame::Event(ev)).await.is_err() {
                        return;
                    }
                }
            }
            let rx = state.events.subscribe();
            stream_events(state.clone(), &mut stream, Some(job_id), rx).await;
        }
        // Job submissions.
        other => {
            let priority = matches!(
                &other,
                Request::Download { priority: true, .. }
                    | Request::Info { priority: true, .. }
                    | Request::Files { priority: true, .. }
                    | Request::Manifests { priority: true, .. }
                    | Request::Diff { priority: true, .. }
                    | Request::Packages { priority: true, .. }
                    | Request::SaveManifest { priority: true, .. }
                    | Request::Workshop { priority: true, .. }
                    | Request::LocalInfo { priority: true, .. }
            );
            let kind = job_kind_of(&other);
            let args_summary = summarize(&other);
            let job_id = state.allocate_job_id();
            let cancel = CancellationToken::new();
            let job = QueuedJob {
                job_id,
                kind,
                request: other,
                priority,
                submitted_at: unix_now(),
                cancel,
                args_summary,
            };
            // Subscribe BEFORE enqueue so we don't miss JobStarted.
            let rx = state.events.subscribe();
            let Ok(position) = state.enqueue(job).await else {
                let _ = write_frame(
                    &mut stream,
                    &Frame::Response(Response::Error {
                        kind: ErrorKind::DaemonBusy,
                        message: "the daemon is stopping and accepts no new jobs".into(),
                    }),
                )
                .await;
                return;
            };
            let _ = write_frame(
                &mut stream,
                &Frame::Response(Response::JobAccepted { job_id, position }),
            )
            .await;
            stream_events(state.clone(), &mut stream, Some(job_id), rx).await;
        }
    }
}

async fn write_end<S>(stream: &mut S, outcome: JobOutcome)
where
    S: AsyncWrite + Unpin,
{
    let JobOutcome { exit_code, error } = outcome;
    // Fails when the client is gone; that is fine.
    let _ = write_frame(stream, &Frame::EndOfStream { exit_code, error }).await;
}

async fn stream_events<S>(
    state: Arc<DaemonState>,
    stream: &mut S,
    filter: Option<JobId>,
    mut rx: tokio::sync::broadcast::Receiver<Event>,
) where
    S: AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => {
                // A job that finished before the shutdown (a refused login
                // fails every job) reports its recorded status.
                let recorded = match filter {
                    Some(want) => state.recent_outcome(want).await,
                    None => None,
                };
                // Otherwise the job was cut off by the shutdown.
                let outcome = recorded.unwrap_or_else(JobOutcome::daemon_stopped);
                write_end(stream, outcome).await;
                return;
            }
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    if let Some(want) = filter
                        && ev.job_id() != Some(want)
                    {
                        continue;
                    }
                    // A JobFinished terminates a single-job attach (filter
                    // = Some(id)) but is just another broadcast to a global
                    // Subscribe (filter = None) -- the TUI / monitor stays
                    // up for the next job.
                    let finished = match (&ev, filter) {
                        (Event::JobFinished { job_id, exit_code }, Some(_)) => {
                            Some((*job_id, *exit_code))
                        }
                        _ => None,
                    };
                    if write_frame(stream, &Frame::Event(ev)).await.is_err() {
                        return; // Client dropped; that is fine.
                    }
                    if let Some((job_id, exit_code)) = finished {
                        // Only a job cancelled in the queue is not recorded.
                        let outcome = state.recent_outcome(job_id).await.unwrap_or(JobOutcome {
                            exit_code,
                            ..JobOutcome::cancelled()
                        });
                        write_end(stream, outcome).await;
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // If the filtered job already finished while we were lagging,
                    // recover its outcome from `recent` and write the terminal
                    // frame. Otherwise resume reading and hope the buffer recovers.
                    if let Some(want) = filter
                        && let Some(outcome) = state.recent_outcome(want).await
                    {
                        write_end(stream, outcome).await;
                        return;
                    }
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

fn job_kind_of(r: &Request) -> JobKind {
    match r {
        Request::Download { .. } => JobKind::Download,
        Request::Info { .. } => JobKind::Info,
        Request::Files { .. } => JobKind::Files,
        Request::Manifests { .. } => JobKind::Manifests,
        Request::Diff { .. } => JobKind::Diff,
        Request::Packages { .. } => JobKind::Packages,
        Request::SaveManifest { .. } => JobKind::SaveManifest,
        Request::Workshop { .. } => JobKind::Workshop,
        Request::LocalInfo { .. } => JobKind::LocalInfo,
        _ => unreachable!("control variants do not produce jobs"),
    }
}

fn summarize(r: &Request) -> String {
    match r {
        Request::Download { args, .. } => {
            format!("download app={} depot={:?}", args.app, args.depot)
        }
        Request::Info { args, .. } => format!("info app={}", args.app),
        Request::Files { args, .. } => format!("files app={:?}", args.app),
        Request::Manifests { args, .. } => format!("manifests app={}", args.app),
        Request::Diff { args, .. } => format!(
            "diff depot={} from={} to={}",
            args.depot, args.from, args.to
        ),
        Request::Packages { args, .. } => format!("packages count={}", args.packages.len()),
        Request::SaveManifest { args, .. } => {
            format!("save-manifest app={} depot={}", args.app, args.depot)
        }
        Request::Workshop { args, .. } => format!("workshop item={}", args.item),
        Request::LocalInfo { .. } => "local-info".to_string(),
        _ => "(control)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::proto::InfoParams;
    use crate::daemon::proto::OutputFormat;

    #[test]
    fn daemon_auth_round_trip_preserves_account() {
        let auth = DaemonAuth::SteamToken {
            account_name: "account".to_string(),
        };

        let encoded = serde_json::to_string(&auth).unwrap();
        let decoded: DaemonAuth = serde_json::from_str(&encoded).unwrap();

        assert_eq!(decoded, auth);
    }

    fn ev_stdout(job_id: JobId, line: &str) -> Event {
        Event::Stdout {
            job_id,
            line: line.into(),
        }
    }

    #[test]
    fn replay_buffer_evicts_oldest_job_when_full() {
        let mut rb = ReplayBuffer::new(2, 10);
        rb.start_job(JobId(1));
        rb.start_job(JobId(2));
        rb.start_job(JobId(3)); // evicts JobId(1)
        assert!(rb.events_for(JobId(1)).is_none());
        assert!(rb.events_for(JobId(2)).is_some());
        assert!(rb.events_for(JobId(3)).is_some());
    }

    #[test]
    fn replay_buffer_caps_events_per_job() {
        let mut rb = ReplayBuffer::new(4, 3);
        rb.start_job(JobId(1));
        for i in 0..5 {
            rb.append(JobId(1), ev_stdout(JobId(1), &format!("line {i}")));
        }
        let events = rb.events_for(JobId(1)).expect("present");
        assert_eq!(events.len(), 3);
        // Oldest two were dropped; events 2,3,4 remain.
        match &events[0] {
            Event::Stdout { line, .. } => assert_eq!(line, "line 2"),
            _ => panic!("expected Stdout"),
        }
    }

    fn fake_queued(state: &DaemonState, priority: bool) -> QueuedJob {
        QueuedJob {
            job_id: state.allocate_job_id(),
            kind: JobKind::Info,
            request: Request::Info {
                args: InfoParams {
                    app: 1,
                    format: Some(OutputFormat::Plain),
                    os: None,
                    show_all: false,
                    branch_password: None,
                    local_keys: false,
                },
                priority,
            },
            priority,
            submitted_at: 0,
            cancel: CancellationToken::new(),
            args_summary: "fake".into(),
        }
    }

    #[tokio::test]
    async fn enqueue_returns_position_zero_for_empty_queue() {
        let s = DaemonState::new(None, 1, 0);
        let pos = s.enqueue(fake_queued(&s, false)).await;
        assert_eq!(pos, Ok(0));
    }

    #[tokio::test]
    async fn priority_jumps_non_priority() {
        let s = DaemonState::new(None, 1, 0);
        s.enqueue(fake_queued(&s, false)).await.expect("accepting");
        s.enqueue(fake_queued(&s, false)).await.expect("accepting");
        let prio_pos = s.enqueue(fake_queued(&s, true)).await;
        assert_eq!(prio_pos, Ok(0), "first priority should land at the head");

        let snap = s.snapshot().await;
        let kinds: Vec<bool> = snap.queue.iter().map(|j| j.priority).collect();
        assert_eq!(kinds, vec![true, false, false]);
    }

    #[tokio::test]
    async fn cancel_queued_removes_and_emits_finished() {
        let s = DaemonState::new(None, 1, 0);
        let mut rx = s.events.subscribe();
        s.enqueue(fake_queued(&s, false)).await.expect("accepting");
        let snap = s.snapshot().await;
        let target = snap.queue[0].job_id;
        s.cancel(target).await.expect("ok");
        let mut saw_finished = false;
        while let Ok(ev) = rx.try_recv() {
            if let Event::JobFinished { job_id, exit_code } = ev {
                assert_eq!(job_id, target);
                assert_eq!(exit_code, 130);
                saw_finished = true;
            }
        }
        assert!(saw_finished, "expected JobFinished after cancel");
    }

    #[tokio::test]
    async fn toggle_priority_moves_across_boundary() {
        let s = DaemonState::new(None, 1, 0);
        s.enqueue(fake_queued(&s, true)).await.expect("accepting");
        s.enqueue(fake_queued(&s, false)).await.expect("accepting");
        let target = s.snapshot().await.queue[1].job_id;
        s.toggle_priority(target).await.expect("ok");
        let kinds: Vec<bool> = s
            .snapshot()
            .await
            .queue
            .iter()
            .map(|j| j.priority)
            .collect();
        assert_eq!(kinds, vec![true, true]);
    }

    use tokio::io::duplex;

    #[tokio::test]
    async fn status_request_round_trips() {
        let s = DaemonState::new(Some("acct".into()), 42, 1000);
        let (mut client, server) = duplex(64 * 1024);
        let server_state = s.clone();
        let server_task = tokio::spawn(async move {
            handle_connection(server_state, server).await;
        });
        crate::daemon::framing::write_frame(&mut client, &Frame::Request(Request::Status))
            .await
            .unwrap();
        let resp = crate::daemon::framing::read_frame(&mut client)
            .await
            .unwrap();
        match resp {
            Frame::Response(Response::Status(snap)) => {
                assert_eq!(snap.daemon_pid, 42);
                assert_eq!(snap.account.as_deref(), Some("acct"));
            }
            other => panic!("wrong: {other:?}"),
        }
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn cancel_active_job_releases_active_lock_promptly() {
        // Construct a DaemonState with a fake active job.
        let s = DaemonState::new(None, 1, 0);
        let active_cancel = CancellationToken::new();
        let record = JobRecord {
            job_id: JobId(99),
            kind: JobKind::Info,
            args_summary: "fake".into(),
            priority: false,
            submitted_at: 0,
            started_at: Some(0),
            finished_at: None,
            exit_code: None,
            error: None,
            progress: None,
        };
        *s.active.lock().await = Some(RunningJob {
            record,
            cancel: active_cancel.clone(),
        });

        // Cancel should return quickly (no lock held across the queue lock).
        let res =
            tokio::time::timeout(std::time::Duration::from_millis(100), s.cancel(JobId(99))).await;
        assert!(res.is_ok(), "cancel timed out -- deadlock?");
        assert!(active_cancel.is_cancelled());
    }
}

#[cfg(test)]
mod login_retry_tests {
    use super::*;
    use crate::errors::CliError;
    use crate::errors::LOGIN_REFUSED_EXIT;
    use std::cell::RefCell;
    use std::time::Duration;

    fn network_error() -> CliError {
        CliError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ))
    }

    fn refused() -> CliError {
        CliError::SavedTokenRejected {
            account: "acct".into(),
            result: steamroom::enums::EResultError::Expired,
        }
    }

    /// Runs `login_until_refused` over scripted login results on paused
    /// time. Returns the second at which each login was attempted.
    async fn run(
        mut results: Vec<Result<u32, CliError>>,
        cancel: &CancellationToken,
    ) -> (Result<u32, LoginStop>, Vec<u64>) {
        results.reverse();
        let start = Instant::now();
        let attempts = RefCell::new(Vec::new());
        let script = RefCell::new(results);
        let outcome = login_until_refused(
            || {
                attempts.borrow_mut().push(start.elapsed().as_secs());
                let next = script
                    .borrow_mut()
                    .pop()
                    .expect("login called more often than scripted");
                async move { next }
            },
            &mut LoginBackoff::new(),
            cancel,
            &CancellationToken::new(),
        )
        .await;
        (outcome, attempts.into_inner())
    }

    #[tokio::test(start_paused = true)]
    async fn refused_token_is_tried_once() {
        let (outcome, attempts) = run(vec![Err(refused()), Ok(1)], &CancellationToken::new()).await;
        assert!(matches!(
            outcome,
            Err(LoginStop::Refused(CliError::SavedTokenRejected { .. }))
        ));
        assert_eq!(attempts, [0]);
    }

    #[tokio::test(start_paused = true)]
    async fn missing_token_without_terminal_is_a_refusal() {
        let (outcome, attempts) = run(
            vec![Err(CliError::InteractiveAuthRequired), Ok(1)],
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            outcome,
            Err(LoginStop::Refused(CliError::InteractiveAuthRequired))
        ));
        assert_eq!(attempts, [0]);
    }

    #[tokio::test(start_paused = true)]
    async fn network_failures_back_off_and_keep_the_job() {
        let (outcome, attempts) = run(
            vec![Err(network_error()), Err(CliError::NoCdnServers), Ok(7)],
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(outcome, Ok(7)));
        assert_eq!(attempts, [0, 30, 90]);
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_after_network_failure_stops() {
        let (outcome, attempts) = run(
            vec![Err(network_error()), Err(refused()), Ok(1)],
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(outcome, Err(LoginStop::Refused(_))));
        assert_eq!(attempts, [0, 30]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_job_stops_retrying() {
        let cancel = CancellationToken::new();
        let (login, ()) = tokio::join!(run(vec![Err(network_error()), Ok(1)], &cancel), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            cancel.cancel();
        });
        let (outcome, attempts) = login;
        assert!(matches!(outcome, Err(LoginStop::Cancelled)));
        assert_eq!(attempts, [0]);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_delay_doubles_up_to_the_cap() {
        let mut backoff = LoginBackoff::new();
        let secs: Vec<u64> = (0..9)
            .map(|_| backoff.failed(Instant::now()).as_secs())
            .collect();
        assert_eq!(secs, vec![30, 60, 120, 240, 480, 960, 1800, 1800, 1800]);
    }

    #[tokio::test]
    async fn refusal_fails_queued_jobs_with_its_status() {
        let state = DaemonState::new(Some("acct".into()), 1, 0);
        for id in [5u64, 6] {
            state.queue.lock().await.push_back(QueuedJob {
                job_id: JobId(id),
                kind: JobKind::Info,
                request: Request::Status,
                priority: false,
                submitted_at: 0,
                cancel: CancellationToken::new(),
                args_summary: String::new(),
            });
        }
        fail_queued_jobs(&state, &JobOutcome::failed(LOGIN_REFUSED_EXIT, "refused")).await;
        assert!(state.queue.lock().await.is_empty());
        let recent: Vec<(u64, Option<i32>)> = state
            .recent
            .lock()
            .await
            .iter()
            .map(|r| (r.job_id.0, r.exit_code))
            .collect();
        assert_eq!(recent, vec![(5, Some(77)), (6, Some(77))]);
    }
}

#[cfg(test)]
mod refusal_shutdown_tests {
    use super::*;
    use crate::daemon::framing::read_frame;
    use crate::daemon::proto::Frame;
    use crate::errors::LOGIN_REFUSED_EXIT;

    fn queued(id: u64) -> QueuedJob {
        QueuedJob {
            job_id: JobId(id),
            kind: JobKind::Info,
            request: Request::Status,
            priority: false,
            submitted_at: 0,
            cancel: CancellationToken::new(),
            args_summary: String::new(),
        }
    }

    fn refusal() -> JobOutcome {
        JobOutcome::failed(LOGIN_REFUSED_EXIT, "login refused")
    }

    async fn end_of_stream<S: tokio::io::AsyncRead + Unpin>(client: &mut S) -> JobOutcome {
        loop {
            match read_frame(client)
                .await
                .expect("frame before the socket closed")
            {
                Frame::EndOfStream { exit_code, error } => return JobOutcome { exit_code, error },
                Frame::Event(_) => continue,
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }

    /// The client attached to a queued job while the login is refused and
    /// the daemon shuts down gets the job's recorded status, whichever of
    /// the finish event and the shutdown it sees first.
    #[tokio::test]
    async fn attached_client_gets_the_refusal_status() {
        for _ in 0..200 {
            let state = DaemonState::new(Some("acct".into()), 1, 0);
            state.enqueue(queued(5)).await.expect("accepting");
            let (mut server, mut client) = tokio::io::duplex(64 * 1024);
            let rx = state.events.subscribe();
            let streaming = {
                let state = state.clone();
                tokio::spawn(async move {
                    stream_events(state, &mut server, Some(JobId(5)), rx).await;
                })
            };
            fail_queued_jobs(&state, &refusal()).await;
            state.shutdown.cancel();
            assert_eq!(end_of_stream(&mut client).await, refusal());
            streaming.await.expect("stream task");
        }
    }

    #[tokio::test]
    async fn stream_of_a_finished_job_reports_its_status_at_shutdown() {
        let state = DaemonState::new(Some("acct".into()), 1, 0);
        state.enqueue(queued(9)).await.expect("accepting");
        fail_queued_jobs(&state, &refusal()).await;
        let (mut server, mut client) = tokio::io::duplex(64 * 1024);
        let rx = state.events.subscribe();
        state.shutdown.cancel();
        stream_events(state.clone(), &mut server, Some(JobId(9)), rx).await;
        assert_eq!(end_of_stream(&mut client).await, refusal());
    }

    /// More jobs than `recent` holds: the first ones are evicted from it and
    /// still report the refusal.
    #[tokio::test]
    async fn long_queue_reports_the_refusal_for_every_job() {
        let state = DaemonState::new(Some("acct".into()), 1, 0);
        for id in 1..=100 {
            state.enqueue(queued(id)).await.expect("accepting");
        }
        fail_queued_jobs(&state, &refusal()).await;
        state.shutdown.cancel();
        for id in 1..=100 {
            let (mut server, mut client) = tokio::io::duplex(64 * 1024);
            let rx = state.events.subscribe();
            stream_events(state.clone(), &mut server, Some(JobId(id)), rx).await;
            assert_eq!(end_of_stream(&mut client).await, refusal());
        }
    }

    /// A job submitted while the refusal drains the queue is either refused
    /// or failed with the refusal status, never left queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn job_submitted_during_the_refusal_is_never_lost() {
        for _ in 0..200 {
            let state = DaemonState::new(Some("acct".into()), 1, 0);
            let submitters: Vec<_> = (1..=8u64)
                .map(|id| {
                    let state = state.clone();
                    tokio::spawn(async move { (id, state.enqueue(queued(id)).await) })
                })
                .collect();
            fail_queued_jobs(&state, &refusal()).await;
            for submitter in submitters {
                let (id, outcome) = submitter.await.expect("submit task");
                match outcome {
                    Err(NotAccepting) => {}
                    Ok(_) => assert_eq!(
                        state.recent_outcome(JobId(id)).await,
                        Some(refusal()),
                        "job {id} was accepted but not failed"
                    ),
                }
            }
            assert!(state.queue.lock().await.is_empty());
            assert_eq!(state.enqueue(queued(99)).await, Err(NotAccepting));
        }
    }
}
