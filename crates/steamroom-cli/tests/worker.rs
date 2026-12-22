//! The daemon's worker against a fake Steam, on paused time: what happens to
//! jobs and logins when the session dies.

mod common;

use common::FakeSteam;
use common::Login;
use common::Reaction::Answer;
use common::Reaction::HangUp;
use common::Reaction::Silence;
use common::manifests_job;
use common::packages_job;
use common::run;
use common::submit;
use std::sync::Arc;
use std::time::Duration;
use steamroom::enums::EResultError;
use steamroom::messages::EMsg;
use steamroom_cli::daemon::proto::FilesParams;
use steamroom_cli::daemon::proto::JobKind;
use steamroom_cli::daemon::proto::LocalInfoParams;
use steamroom_cli::daemon::proto::Request;
use steamroom_cli::daemon::proto::SaveManifestParams;
use steamroom_cli::daemon::server::DaemonState;
use steamroom_cli::daemon::server::WorkerExit;
use steamroom_cli::daemon::server::worker_loop_with_login;
use steamroom_cli::errors::CliError;
use steamroom_cli::errors::LOGIN_REFUSED_EXIT;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Start a worker that logged in when the daemon started.
async fn start(steam: &FakeSteam) -> (Arc<DaemonState>, JoinHandle<WorkerExit>) {
    let client = steam.clone().login().await.expect("first login");
    let state = DaemonState::new(Some("acct".into()), 1, 0);
    let worker = tokio::spawn({
        let state = state.clone();
        let steam = steam.clone();
        async move { worker_loop_with_login(state, Some(client), || steam.clone().login()).await }
    });
    (state, worker)
}

fn refused() -> CliError {
    CliError::SavedTokenRejected {
        account: "acct".into(),
        result: EResultError::Expired,
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_lost_while_idle_is_replaced_by_the_next_job_only() {
    let steam = FakeSteam::new(vec![
        Login::Session(vec![Answer]),
        Login::Session(vec![Answer]),
    ]);
    let (state, _worker) = start(&steam).await;
    let first = run(&state, packages_job()).await;

    steam.hang_up();
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(steam.attempts(), 1, "an idle daemon does not log in again");

    let second = run(&state, packages_job()).await;
    assert_eq!(steam.attempts(), 2);
    for job in [first, second] {
        assert_eq!(state.recent_outcome(job).await.unwrap().exit_code, 0);
    }
    assert_eq!(
        steam.requests().len(),
        2,
        "the second job never used the dead session"
    );
}

#[tokio::test(start_paused = true)]
async fn a_job_that_finds_the_session_dead_runs_once_more() {
    let steam = FakeSteam::new(vec![
        Login::Session(vec![HangUp]),
        Login::Session(vec![Answer]),
    ]);
    let (state, _worker) = start(&steam).await;
    let job = run(&state, packages_job()).await;
    assert_eq!(state.recent_outcome(job).await.unwrap().exit_code, 0);
    assert_eq!(steam.attempts(), 2);
    assert_eq!(steam.requests().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_job_is_retried_only_once() {
    let steam = FakeSteam::new(vec![
        Login::Session(vec![HangUp]),
        Login::Session(vec![HangUp]),
    ]);
    let (state, _worker) = start(&steam).await;
    let job = run(&state, packages_job()).await;
    let outcome = state.recent_outcome(job).await.unwrap();
    assert_eq!(outcome.exit_code, 1);
    let error = outcome.error.expect("a failed job has an error");
    assert!(error.contains("Steam session ended"), "{error}");
    assert_eq!(steam.attempts(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_job_steam_answered_is_not_repeated() {
    let steam = FakeSteam::new(vec![
        Login::Session(vec![Answer, HangUp]),
        Login::Session(vec![Answer]),
    ]);
    let (state, _worker) = start(&steam).await;
    let job = run(&state, manifests_job()).await;
    assert_eq!(state.recent_outcome(job).await.unwrap().exit_code, 1);
    assert_eq!(steam.attempts(), 1);
    assert_eq!(
        steam.requests(),
        vec![
            EMsg::CLIENT_PICS_ACCESS_TOKEN_REQUEST,
            EMsg::CLIENT_PICS_PRODUCT_INFO_REQUEST,
        ]
    );

    let next = run(&state, packages_job()).await;
    assert_eq!(state.recent_outcome(next).await.unwrap().exit_code, 0);
    assert_eq!(steam.attempts(), 2, "the next job got a new session");
}

#[tokio::test(start_paused = true)]
async fn a_refusal_during_the_new_login_stops_the_daemon() {
    let steam = FakeSteam::new(vec![Login::Session(vec![HangUp]), Login::Fails(refused())]);
    let (state, worker) = start(&steam).await;
    let first = submit(&state, packages_job()).await;
    let queued = submit(&state, packages_job()).await;

    let exit = worker.await.unwrap();
    assert!(
        matches!(
            exit,
            WorkerExit::LoginRefused(CliError::SavedTokenRejected { .. })
        ),
        "{exit:?}"
    );
    assert_eq!(steam.attempts(), 2, "a refused token is tried once");
    for job in [first, queued] {
        let outcome = state.recent_outcome(job).await.unwrap();
        assert_eq!(outcome.exit_code, LOGIN_REFUSED_EXIT);
        assert_eq!(outcome.error, Some(refused().to_string()));
    }
}

/// Steam accepts every login and ends the session at its first request.
#[tokio::test(start_paused = true)]
async fn sessions_that_die_at_once_do_not_cost_a_login_per_job() {
    let logins = (0..10).map(|_| Login::Session(vec![HangUp])).collect();
    let steam = FakeSteam::new(logins);
    let state = DaemonState::new(None, 1, 0);
    let mut jobs = Vec::new();
    for _ in 0..10 {
        jobs.push(submit(&state, packages_job()).await);
    }
    let start = Instant::now();
    let _worker = tokio::spawn({
        let state = state.clone();
        let steam = steam.clone();
        async move { worker_loop_with_login(state, None, || steam.clone().login()).await }
    });

    tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    assert_eq!(steam.attempts_since(start), [0, 30, 90, 210, 450]);
    tokio::time::sleep(Duration::from_secs(2 * 3600)).await;
    assert_eq!(
        steam.attempts_since(start),
        [0, 30, 90, 210, 450, 930, 1890, 3690, 5490, 7290]
    );
    for job in jobs {
        assert_eq!(state.recent_outcome(job).await.unwrap().exit_code, 1);
    }
}

/// An answer alone does not end the backoff: Steam answers the first job of
/// each session and hangs up a minute later.
#[tokio::test(start_paused = true)]
async fn short_sessions_that_answer_keep_the_backoff() {
    let logins = (0..4).map(|_| Login::Session(vec![Answer])).collect();
    let steam = FakeSteam::new(logins);
    let (state, _worker) = start(&steam).await;
    run(&state, packages_job()).await;
    let mut waits = Vec::new();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(60)).await;
        steam.hang_up();
        let lost = Instant::now();
        run(&state, packages_job()).await;
        waits.extend(steam.attempts_since(lost));
    }
    assert_eq!(waits, [30, 60, 120]);
}

#[tokio::test(start_paused = true)]
async fn a_session_that_lasted_and_answered_resets_the_backoff() {
    let steam = FakeSteam::new(vec![
        Login::Session(vec![HangUp]),
        Login::Session(vec![Answer]),
        Login::Session(vec![Answer]),
    ]);
    let (state, _worker) = start(&steam).await;
    let begin = Instant::now();
    run(&state, packages_job()).await;
    assert_eq!(steam.attempts_since(begin)[1..], [30]);

    tokio::time::sleep(Duration::from_secs(31 * 60)).await;
    steam.hang_up();
    let lost = Instant::now();
    run(&state, packages_job()).await;
    assert_eq!(steam.attempts_since(lost), [0]);
}

/// The peer goes silent and leaves the connection open.
#[tokio::test(start_paused = true)]
async fn a_silent_steam_does_not_hang_the_worker() {
    let steam = FakeSteam::new(vec![
        Login::Session(vec![Silence]),
        Login::Session(vec![Answer, Answer, Silence]),
        Login::Session(vec![Answer]),
    ]);
    let (state, _worker) = start(&steam).await;
    let begin = Instant::now();
    let unanswered = run(&state, packages_job()).await;
    assert_eq!(state.recent_outcome(unanswered).await.unwrap().exit_code, 0);
    // The call's deadline, then the wait before the new login.
    assert_eq!(begin.elapsed().as_secs(), 10 + 30);

    let half_answered = run(&state, manifests_job()).await;
    let outcome = state.recent_outcome(half_answered).await.unwrap();
    assert_eq!(outcome.exit_code, 1, "not repeated");
    assert_eq!(steam.attempts(), 2);
    run(&state, packages_job()).await;
    assert_eq!(steam.attempts(), 3);
}

/// The CDN servers take the connection and stay silent. On paused time their
/// timeouts pass as soon as nothing else is left to do.
#[tokio::test(start_paused = true)]
async fn a_silent_cdn_fails_the_job_and_names_the_manifest() {
    // Depot key, CDN servers, request code, CDN auth token.
    let steam = FakeSteam::new(vec![Login::Session(vec![Answer; 4])]);
    let mut listeners = Vec::new();
    let mut ports = Vec::new();
    for _ in 0..2 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        ports.push(listener.local_addr().unwrap().port());
        listeners.push(listener);
    }
    steam.set_cdn(ports);
    let (state, _worker) = start(&steam).await;
    let output = tempfile::tempdir().unwrap();
    let request = Request::SaveManifest {
        args: SaveManifestParams {
            app: 221100,
            depot: 221101,
            manifest: Some(3166467706402719001),
            branch: None,
            output: output.path().to_str().unwrap().to_owned(),
        },
        priority: false,
    };
    let job = run(&state, (JobKind::SaveManifest, request)).await;

    let outcome = state.recent_outcome(job).await.unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.error.unwrap(),
        "downloading manifest 3166467706402719001 of depot 221101 failed on every CDN server: \
         CDN server 127.0.0.1 stopped responding"
    );
}

/// Steam is out of reach, but these jobs only read local files.
#[tokio::test(start_paused = true)]
async fn jobs_without_a_session_do_not_log_in() {
    let steam = FakeSteam::new(Vec::new());
    let state = DaemonState::new(None, 1, 0);
    let _worker = tokio::spawn({
        let state = state.clone();
        let steam = steam.clone();
        async move { worker_loop_with_login(state, None, || steam.clone().login()).await }
    });
    let begin = Instant::now();
    let local_info = Request::LocalInfo {
        args: LocalInfoParams {
            format: None,
            user: None,
            users: true,
        },
        priority: false,
    };
    // Fails where no Steam is installed.
    run(&state, (JobKind::LocalInfo, local_info)).await;

    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.manifest");
    let files = Request::Files {
        args: FilesParams {
            app: None,
            depot: None,
            manifest: None,
            manifest_file: Some(missing.to_str().unwrap().to_owned()),
            depot_key: None,
            branch: None,
            branch_password: None,
            os: None,
            format: None,
            raw: false,
            bytes: false,
        },
        priority: false,
    };
    let job = run(&state, (JobKind::Files, files)).await;
    assert_eq!(state.recent_outcome(job).await.unwrap().exit_code, 1);
    assert_eq!(steam.attempts(), 0);
    assert_eq!(begin.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_new_login_that_fails_for_another_reason_waits_and_keeps_the_job() {
    let steam = FakeSteam::new(vec![
        Login::Session(vec![HangUp]),
        Login::Fails(CliError::NoCdnServers),
        Login::Session(vec![Answer]),
    ]);
    let (state, _worker) = start(&steam).await;
    let start = Instant::now();
    let job = run(&state, packages_job()).await;
    assert_eq!(state.recent_outcome(job).await.unwrap().exit_code, 0);
    assert_eq!(steam.attempts(), 3);
    assert!(start.elapsed() >= Duration::from_secs(30));
}
