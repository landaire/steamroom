//! Daemon lifecycle: PID file, launch (Unix double-fork+exec), stop.
//!
//! On Unix the launch sequence is: parse CLI, authenticate in the
//! foreground (so Steam Guard works), save the refresh token via the
//! existing `save_token` path, fork once to escape the controlling
//! terminal, `setsid`, fork again, then `exec` the same binary with a
//! `--daemon-resume` flag. The resumed child rebuilds a fresh tokio
//! runtime, re-authenticates using the saved token (fast, no prompts),
//! binds the socket, and enters the accept loop. The original parent
//! waits on a pipe for the resumed child to report its PID, prints the
//! info block, and exits 0.

use crate::daemon::ipc::socket_name_string;
use crate::daemon::server::DaemonState;
use crate::errors::CliError;
use std::path::PathBuf;

/// PID file and log file live in a stable per-user cache dir so they
/// can be found from any shell. `$TMPDIR` on macOS is session-specific
/// (`/var/folders/<hash>/T/`), which would cause `daemon info` and
/// `daemon stop` to miss the daemon from a different shell session.
fn cache_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(dir).join("steamroom");
    }
    // Windows has no HOME, so resolve %LOCALAPPDATA% via dirs_next before
    // the HOME branch. Checked first on Windows because a stray HOME (set
    // by Git Bash, MSYS, etc.) would otherwise route the PID file to a
    // drive-relative `\.cache\steamroom`, which `daemon info` and the
    // history reload would miss when the CLI is launched from a different
    // drive.
    #[cfg(windows)]
    if let Some(dir) = dirs_next::cache_dir() {
        return dir.join("steamroom");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".cache").join("steamroom");
    }
    // Last resort: /tmp + uid so we at least match the socket location.
    PathBuf::from("/tmp").join(format!("steamroom-{}", unix_uid()))
}

pub fn pid_file_path() -> PathBuf {
    cache_dir().join("daemon.pid")
}

#[cfg(unix)]
fn unix_uid() -> u32 {
    unsafe { libc::getuid() }
}
#[cfg(not(unix))]
fn unix_uid() -> u32 {
    0
}

pub fn write_pid_file(pid: u32) -> Result<(), CliError> {
    let path = pid_file_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(CliError::Io)?;
    }
    std::fs::write(&path, format!("{pid}\n")).map_err(CliError::Io)
}

pub fn read_pid_file() -> Result<u32, CliError> {
    let data = std::fs::read_to_string(pid_file_path()).map_err(CliError::Io)?;
    data.trim()
        .parse::<u32>()
        .map_err(|e| CliError::MalformedFrame(format!("pid file: {e}")))
}

pub fn remove_pid_file() {
    let _ = std::fs::remove_file(pid_file_path());
}

/// Render the `daemon info` block to stdout. Does NOT contact the
/// daemon. Useful for diagnosing a wedged daemon.
pub fn render_daemon_info() {
    let path = pid_file_path();
    println!("pid file: {}", path.display());
    match read_pid_file() {
        Ok(pid) => println!("pid     : {pid}"),
        Err(_) => println!("pid     : (none; no daemon recorded)"),
    }
    println!("socket  : {}", socket_name_string());
    println!("stop    : steamroom daemon stop");
}

pub fn log_path() -> PathBuf {
    cache_dir().join("daemon.log")
}

/// Path to the JSON file where the daemon persists its `recent` ring on
/// shutdown and reloads on startup. Co-located with the PID and log.
pub fn recent_history_path() -> PathBuf {
    cache_dir().join("recent.json")
}

/// Load persisted recent-job history, if any, into the given state's
/// ring. Silent on failure -- a missing or corrupt file just means we
/// start with an empty history.
pub async fn load_recent_history(state: &DaemonState) {
    let path = recent_history_path();
    let Ok(data) = std::fs::read_to_string(&path) else {
        return;
    };
    if let Err(e) = restore_history(state, &data).await {
        tracing::warn!(
            "recent history at {} is corrupt; ignoring: {e}",
            path.display()
        );
    }
}

async fn restore_history(state: &DaemonState, data: &str) -> Result<(), serde_json::Error> {
    let records: Vec<crate::daemon::proto::JobRecord> = serde_json::from_str(data)?;
    // Continue the numbering, so an id in the log, in `status`, and in
    // `attach` names one job across restarts.
    if let Some(last) = records.iter().map(|r| r.job_id.0).max() {
        state
            .next_job_id
            .fetch_max(last + 1, std::sync::atomic::Ordering::Relaxed);
    }
    let mut recent = state.recent.lock().await;
    for r in records {
        recent.push(r);
    }
    Ok(())
}

/// Snapshot the recent ring to disk. Best-effort: any I/O failure is
/// logged but does not block shutdown.
pub async fn save_recent_history(state: &DaemonState) {
    let path = recent_history_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let records: Vec<_> = state.recent.lock().await.iter().cloned().collect();
    match serde_json::to_string(&records) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&path, json) {
                tracing::warn!("failed to write recent history to {}: {e}", path.display());
            }
        }
        Err(e) => {
            tracing::warn!("failed to serialize recent history: {e}");
        }
    }
}

/// Spawn the daemon child detached from this process and probe the
/// socket until it binds.
///
/// On Unix we use `pre_exec` to call `setsid` so the child becomes its
/// own session leader (no controlling terminal). On Windows we set
/// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` so the child has no
/// console attached and survives the parent's exit. Both platforms
/// redirect the child's stdin/stdout/stderr to the daemon log file
/// before spawn so the user sees nothing from the daemon on this
/// terminal.
///
/// The parent does NOT wait on the spawned child. It instead polls the
/// daemon socket via `wait_for_socket` to confirm `serve_resumed`'s
/// `bind_listener` actually succeeded; on timeout it prints a failure
/// pointing at the log instead of an unfounded success banner.
pub fn detach_and_exec_resume(
    daemon_auth: &DaemonAuth,
    log_path: &std::path::Path,
) -> Result<(), CliError> {
    use std::process::Command;
    use std::process::Stdio;

    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(CliError::Io)?;
    }
    let log_out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(CliError::Io)?;
    let log_err = log_out.try_clone().map_err(CliError::Io)?;

    let exe = std::env::current_exe().map_err(CliError::Io)?;
    let mut cmd = Command::new(exe);
    // `daemon start` is included only to satisfy clap's subcommand
    // requirement. `main()` checks `cli.daemon_resume` first and routes
    // to `serve_resumed` before the subcommand handler runs.
    let encoded_auth = serde_json::to_string(daemon_auth)?;
    cmd.arg("--daemon-resume")
        .arg(encoded_auth)
        .arg("daemon")
        .arg("start");
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(log_out));
    cmd.stderr(Stdio::from(log_err));

    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` is async-signal-safe and has no Rust
        // invariants to uphold. `pre_exec` runs after fork() and before
        // execve() so this happens in the child only.
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // From winbase.h:
        //   DETACHED_PROCESS          = 0x00000008
        //   CREATE_NEW_PROCESS_GROUP  = 0x00000200
        // Together: the child has no console attached, is in its own
        // process group, and is unaffected by Ctrl-C delivered to the
        // launching console.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = cmd.spawn().map_err(CliError::Io)?;
    let pid = child.id();

    match wait_for_socket(std::time::Duration::from_secs(5), &mut child) {
        SocketWait::Bound => {}
        SocketWait::ChildExited(status) => {
            // The child's status says why, e.g. 77 for a refused login;
            // relay it so `daemon start` and auto-spawn report the same.
            eprintln!("steamroom daemon (pid {pid}) exited before binding its socket: {status}");
            eprintln!("check the log for the failure:");
            eprintln!("  {}", log_path.display());
            std::process::exit(relayed_exit_code(status));
        }
        SocketWait::TimedOut => {
            eprintln!("steamroom daemon (pid {pid}) failed to bind socket within 5s");
            eprintln!("check the log for the failure:");
            eprintln!("  {}", log_path.display());
            std::process::exit(1);
        }
    }
    // Detach: don't reap the child. On Unix it gets reparented to init
    // when this process exits; on Windows the new process group keeps
    // it alive independently.
    std::mem::forget(child);
    #[cfg(windows)]
    let manual_kill = format!("taskkill /PID {pid} /F");
    #[cfg(not(windows))]
    let manual_kill = format!("kill {pid}");
    println!("steamroom daemon started");
    println!("  pid    : {pid}");
    println!("  socket : {}", socket_name_string());
    println!("  stop   : steamroom daemon stop    (or: {manual_kill})");
    println!("  logs   : {}", log_path.display());
    std::process::exit(0);
}

/// How waiting for the daemon child's socket ended.
enum SocketWait {
    Bound,
    ChildExited(std::process::ExitStatus),
    TimedOut,
}

/// The status `daemon start` exits with when its daemon child exited
/// first: the child's own code, or 1 when a signal ended it.
fn relayed_exit_code(status: std::process::ExitStatus) -> i32 {
    // No code means a signal ended the child: a plain failure.
    status.code().unwrap_or(1)
}

/// Poll the daemon socket until `Status` round-trips successfully, the
/// child exits, or `timeout` elapses. Used by the parent of
/// `detach_and_exec_resume` to verify the grandchild actually finished
/// `serve_resumed`'s `bind_listener` step before reporting success.
fn wait_for_socket(timeout: std::time::Duration, child: &mut std::process::Child) -> SocketWait {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return SocketWait::TimedOut,
    };
    rt.block_on(async move {
        let deadline = std::time::Instant::now() + timeout;
        let mut delay = std::time::Duration::from_millis(50);
        while std::time::Instant::now() < deadline {
            if crate::daemon::ipc::probe_peer().await.is_ok() {
                return SocketWait::Bound;
            }
            if let Ok(Some(status)) = child.try_wait() {
                return SocketWait::ChildExited(status);
            }
            tokio::time::sleep(delay).await;
            // Backoff: 50ms, 100ms, 200ms, then 200ms thereafter.
            delay = (delay * 2).min(std::time::Duration::from_millis(200));
        }
        SocketWait::TimedOut
    })
}

use crate::cli::Cli;
use crate::commands::shared;
use crate::daemon::ipc;
use crate::daemon::server::DaemonAuth;
use crate::daemon::server::WorkerExit;
use crate::daemon::server::daemon_login;
use crate::daemon::server::handle_connection;
use crate::daemon::server::worker_loop;
use crate::daemon::tracing_layer::JobIdAttachmentInstaller;
use crate::daemon::tracing_layer::JobScopedLogLayer;

/// Authenticate before detaching when the selected mode needs an interactive
/// terminal. The returned mode is passed to the resumed process and remains
/// fixed across reconnects.
pub async fn launch_daemon_authenticate(cli: &Cli) -> Result<DaemonAuth, CliError> {
    // Fail fast if a daemon is already up.
    if ipc::probe_peer().await.is_ok() {
        return Err(CliError::DaemonAlreadyRunning);
    }
    // Clear a stale PID file pointing at a dead process.
    if let Ok(stale_pid) = read_pid_file()
        && !pid_is_alive(stale_pid)
    {
        remove_pid_file();
    }

    let auth = &cli.auth;
    let has_explicit_auth = auth.username.is_some()
        || auth.password.is_some()
        || auth.qr
        || auth.use_steam_token
        || auth.device_name.is_some();

    if !has_explicit_auth {
        if let Some((account_name, _)) = shared::detect_steam_user()? {
            return Ok(DaemonAuth::SavedToken { account_name });
        }

        return Ok(DaemonAuth::Anonymous);
    }

    if auth.use_steam_token {
        let builder = steamroom_client::login::LoginBuilder::new()
            .device_name(auth.device_name.as_deref().unwrap_or("steamroom"));
        let (client, account_name) =
            shared::login_with_steam_token(builder, auth.username.as_deref()).await?;
        drop(client);
        return Ok(DaemonAuth::SteamToken { account_name });
    }

    let client = shared::connect_and_login(auth, None).await?;
    let username = match auth.username.clone() {
        Some(username) => username,
        None => shared::detect_steam_user()?
            .map(|(username, _)| username)
            .ok_or(CliError::InteractiveAuthRequired)?,
    };
    if shared::load_saved_token(&username)?.is_none() {
        return Err(CliError::DaemonPersistenceRequired);
    }
    drop(client);
    Ok(DaemonAuth::SavedToken {
        account_name: username,
    })
}

/// `kill(pid, 0)` returns 0 if the process exists and we have signal
/// permission, ESRCH if the pid is unknown, EPERM if it exists but is
/// owned by another user. Both EPERM and 0 count as "alive" -- a pid
/// we cannot signal is still occupying the pid namespace.
#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    // SAFETY: libc::kill is always safe to call with signal 0.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    // SAFETY: __error()/errno_location depending on platform, but the
    // io::Error::last_os_error() wrapper handles both.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}
#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    true
}

/// The actual long-lived daemon process, post-exec. Builds a fresh
/// tokio runtime above this; this just runs the accept loop.
pub async fn serve_resumed(encoded_auth: String, _cli: Cli) -> Result<(), CliError> {
    let daemon_auth: DaemonAuth = serde_json::from_str(&encoded_auth)?;
    let initial_client = match daemon_auth {
        DaemonAuth::Anonymous => None,
        _ => Some(daemon_login(&daemon_auth).await?),
    };

    let listener = ipc::bind_listener().await?;

    let pid = std::process::id();
    write_pid_file(pid)?;
    let account_label = daemon_auth.account_name().map(ToOwned::to_owned);
    let state = DaemonState::new(account_label, pid, unix_now_lifecycle());

    // Seed the recent ring from disk so `daemon status` and `daemon
    // attach` see jobs from prior daemon lifetimes.
    load_recent_history(&state).await;

    use tracing_subscriber::filter::LevelFilter;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    // Log first-party crates only. Without a filter this logged every
    // h2/tcp/hyper TRACE line, which grew the daemon log to tens of GB and
    // filled the disk over a long run. Silencing third-party crates caps
    // that volume; honor RUST_LOG when the operator wants more.
    let _ = tracing_subscriber::registry()
        .with(crate::commands::shared::log_filter(LevelFilter::INFO))
        .with(tracing_subscriber::fmt::layer())
        .with(JobIdAttachmentInstaller)
        .with(JobScopedLogLayer::new(state.events.clone()))
        .try_init();

    let worker_state = state.clone();
    let worker_client = initial_client;
    let mut worker_task = Some(tokio::spawn(async move {
        worker_loop(worker_state, worker_client, daemon_auth).await
    }));
    // Set when Steam refused the login; the daemon exits with its status.
    let mut login_refused = None;
    // Open connections, so their final frames are written before the
    // process exits.
    let mut connections: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // Collector that drains the broadcast channel into per-job replay
    // rings. Exits cleanly when the broadcast sender drops.
    crate::daemon::server::spawn_replay_collector(state.clone());

    loop {
        // worker_task is always Some here; the None arm is unreachable but
        // avoids an unwrap().
        let join_arm = match worker_task {
            Some(ref mut h) => h,
            None => break,
        };
        tokio::select! {
            _ = state.shutdown.cancelled() => break,
            res = join_arm => {
                // Worker ended -- graceful drain, panic, or abort.
                match res {
                    Ok(WorkerExit::Drained) => tracing::info!("worker_loop exited"),
                    Ok(WorkerExit::LoginRefused(e)) => {
                        tracing::error!("Steam refused the login, stopping: {e}");
                        login_refused = Some(e);
                    }
                    Err(ref e) if e.is_panic() => tracing::error!("worker_loop panicked: {e}"),
                    Err(ref e) => tracing::warn!("worker_loop join error: {e}"),
                }
                worker_task = None;
                state.shutdown.cancel();
                break;
            }
            res = ipc::accept(&listener) => match res {
                Ok(stream) => {
                    let st = state.clone();
                    connections.retain(|c| !c.is_finished());
                    connections.push(tokio::spawn(handle_connection(st, stream)));
                }
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                }
            }
        }
    }

    let _ = state.events.send(crate::daemon::proto::Event::Log {
        job_id: None,
        level: crate::daemon::proto::LogLevel::Info,
        target: "daemon".into(),
        message: "shutting down".into(),
    });
    // If the accept loop exited via shutdown.cancelled() (not via the worker
    // arm), worker_task is still Some -- abort it.
    if let Some(h) = worker_task {
        h.abort();
        let _ = h.await;
    }
    crate::daemon::server::fail_unfinished_jobs(&state).await;
    // Shutdown is cancelled, so every stream writes its EndOfStream (the
    // recorded status of a finished job) and returns; a client that stopped
    // reading must not hold the daemon up.
    let _ = tokio::time::timeout(
        CONNECTION_FLUSH_GRACE,
        futures::future::join_all(connections),
    )
    .await;
    // Persist the recent ring so the next daemon launch shows job
    // history across restarts.
    save_recent_history(&state).await;
    remove_pid_file();
    match login_refused {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// How long the exiting daemon waits for open connections to write their
/// final frames.
const CONNECTION_FLUSH_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

fn unix_now_lifecycle() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use crate::daemon::proto::JobId;

    /// A `recent.json` written by a daemon of protocol version 2.
    const VERSION_2: &str = r#"[
        {"job_id":171,"kind":"SaveManifest","args_summary":"save-manifest app=221100 depot=221101",
         "priority":false,"submitted_at":1797979477,"started_at":1797979477,
         "finished_at":1797979478,"exit_code":1,"progress":null},
        {"job_id":172,"kind":"Info","args_summary":"info app=480","priority":false,
         "submitted_at":1797979481,"started_at":1797979481,"finished_at":1797979482,
         "exit_code":0,"progress":null}
    ]"#;

    #[tokio::test]
    async fn job_ids_go_on_after_an_upgrade_from_version_2() {
        let state = DaemonState::new(None, 1, 0);
        restore_history(&state, VERSION_2).await.expect("readable");

        let failed = state.recent_outcome(JobId(171)).await.expect("restored");
        assert_eq!(failed.exit_code, 1);
        assert_eq!(failed.error, None);
        assert_eq!(state.allocate_job_id(), JobId(173));
    }
}

// `from_raw` takes a wait status on Unix and a plain exit code on Windows.
#[cfg(all(test, unix))]
mod relay_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn daemon_start_relays_the_childs_status() {
        assert_eq!(
            relayed_exit_code(std::process::ExitStatus::from_raw(77 << 8)),
            77
        );
        assert_eq!(
            relayed_exit_code(std::process::ExitStatus::from_raw(1 << 8)),
            1
        );
    }

    #[test]
    fn a_signalled_child_is_a_plain_failure() {
        // Killed by SIGKILL: no exit code.
        assert_eq!(relayed_exit_code(std::process::ExitStatus::from_raw(9)), 1);
    }
}
