//! A failed job's error reaches the daemon log and the client. This is the
//! only test in its binary: it installs the process-wide subscriber.

mod common;

use common::FakeSteam;
use common::Login;
use common::Reaction::Answer;
use common::Reaction::HangUp;
use common::manifests_job;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use steamroom_cli::commands::shared::log_filter;
use steamroom_cli::daemon::client::attach_loop;
use steamroom_cli::daemon::framing::read_frame;
use steamroom_cli::daemon::framing::write_frame;
use steamroom_cli::daemon::proto::Event;
use steamroom_cli::daemon::proto::Frame;
use steamroom_cli::daemon::proto::JobId;
use steamroom_cli::daemon::proto::LogLevel;
use steamroom_cli::daemon::proto::Response;
use steamroom_cli::daemon::server::DaemonState;
use steamroom_cli::daemon::server::handle_connection;
use steamroom_cli::daemon::server::worker_loop_with_login;
use steamroom_cli::daemon::tracing_layer::JobIdAttachmentInstaller;
use steamroom_cli::daemon::tracing_layer::JobScopedLogLayer;
use steamroom_cli::errors::CliError;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// The lines written since the last call.
    fn take(&self) -> Vec<String> {
        let bytes = std::mem::take(&mut *self.0.lock().unwrap());
        let text = String::from_utf8(bytes).expect("the log is text");
        text.lines().map(str::to_owned).collect()
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_job_reaches_the_log_and_the_client() {
    let state = DaemonState::new(None, 1, 0);
    let log = Log::default();
    // The layers of the daemon process, writing to a buffer.
    let writer = log.clone();
    tracing_subscriber::registry()
        .with(log_filter(LevelFilter::INFO))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(move || writer.clone()),
        )
        .with(JobIdAttachmentInstaller)
        .with(JobScopedLogLayer::new(state.events.clone()))
        .init();

    // The job gets one answer, then the session dies: it fails for good.
    let steam = FakeSteam::new(vec![Login::Session(vec![Answer, HangUp])]);
    tokio::spawn({
        let state = state.clone();
        let steam = steam.clone();
        async move { worker_loop_with_login(state, None, || steam.clone().login()).await }
    });

    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let connection = tokio::spawn(handle_connection(state.clone(), server));
    let (_, request) = manifests_job();
    write_frame(&mut client, &Frame::Request(request))
        .await
        .unwrap();
    let Frame::Response(Response::JobAccepted { job_id, .. }) =
        read_frame(&mut client).await.unwrap()
    else {
        panic!("job not accepted");
    };
    connection.await.unwrap();

    // Copy the stream, so its events can be checked and the client's own
    // reader still sees all of it.
    let (mut copy_tx, mut copy_rx) = tokio::io::duplex(1024 * 1024);
    let mut forwarded = Vec::new();
    loop {
        let frame = read_frame(&mut client).await.unwrap();
        write_frame(&mut copy_tx, &frame).await.unwrap();
        match frame {
            Frame::Event(Event::Log {
                job_id: Some(id),
                level: LogLevel::Error,
                message,
                ..
            }) if id == job_id => forwarded.push(message),
            Frame::EndOfStream { .. } => break,
            _ => {}
        }
    }

    let expected = "Steam session ended: connection lost: disconnected";
    let daemon_log = log.take();
    let errors: Vec<&String> = daemon_log
        .iter()
        .filter(|line| line.contains("ERROR"))
        .collect();
    assert_eq!(errors.len(), 1, "{daemon_log:#?}");
    assert!(errors[0].contains(&format!("job{{job_id={}}}", job_id.0)));
    assert!(errors[0].contains(expected), "{}", errors[0]);
    assert_eq!(forwarded, vec![format!("job failed: {expected}")]);

    // What `--use-daemon` does with the stream: the error it exits with is
    // printed by `main`, and the forwarded line passes its log filter.
    let err = attach_loop(&mut copy_rx, job_id, true, true)
        .await
        .expect_err("the job failed");
    assert_eq!(err.to_string(), expected);
    assert_eq!(err.exit_code(), 1);
    let client_log = log.take();
    assert!(
        client_log
            .iter()
            .any(|line| line.contains("ERROR") && line.contains(expected)),
        "{client_log:#?}"
    );

    // Even an end without a reason prints something.
    let silent = CliError::JobFailed {
        job_id: JobId(105),
        exit_code: 130,
        error: None,
    };
    assert_eq!(
        silent.to_string(),
        "job #105 ended with status 130 and no reason recorded"
    );
    assert_eq!(silent.exit_code(), 130);
}
