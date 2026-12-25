use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};

use crate::job_scheduler::BoxFuture;
use crate::lifespan::LifespanInputs;
use crate::lifespan::error::LifespanError;
use crate::proxy_cli::deps::CliParts;
use crate::proxy_cli::deps::ports::LifespanRunner;

use super::doubles::{Recorder, RecordingBackends};
use super::support::{run, serving_parts};

const HYPERCORN_CIPHERS: &str = "LiteLLM: --ciphers is not applied when using --run_hypercorn.";

#[derive(Clone, Default)]
struct ListenerRunner {
    seen: Arc<Mutex<Vec<ListenerOptions>>>,
}

impl LifespanRunner for ListenerRunner {
    fn run(&self, inputs: LifespanInputs) -> BoxFuture<'_, Result<(), LifespanError>> {
        self.seen.lock().unwrap().push(inputs.listener);
        Box::pin(async { Ok(()) })
    }
}

fn listener_parts(recorder: &Recorder, runner: &ListenerRunner) -> CliParts {
    let mut parts = serving_parts(recorder);
    parts.lifespan = Some(Arc::new(runner.clone()));
    parts.backends = Some(Arc::new(RecordingBackends {
        recorder: recorder.clone(),
    }));
    parts
}

fn backend_entry(recorder: &Recorder) -> Option<String> {
    recorder
        .entries()
        .into_iter()
        .find(|entry| entry.starts_with("backend "))
}

#[test]
fn the_uvicorn_lifespan_gets_the_listener_options() {
    let recorder = Recorder::default();
    let runner = ListenerRunner::default();
    let outcome = run(
        &[
            "--keepalive_timeout",
            "12",
            "--limit_concurrency",
            "3",
            "--max_requests_before_restart",
            "50",
            "--ssl_certfile_path",
            "cert.pem",
            "--ssl_keyfile_path",
            "key.pem",
        ],
        &[("MAX_REQUESTS_BEFORE_RESTART_JITTER", "4")],
        &listener_parts(&recorder, &runner),
    );
    assert_eq!(outcome.code, ExitCode::from(0), "{}", outcome.stderr);
    let expected = ListenerOptions {
        keep_alive_seconds: 12,
        limit_concurrency: NonZeroUsize::new(3),
        max_requests: Some(RequestLimit {
            limit: 50,
            jitter: 4,
        }),
        tls: Some(TlsFiles {
            certfile: PathBuf::from("cert.pem"),
            keyfile: PathBuf::from("key.pem"),
        }),
    };
    assert_eq!(*runner.seen.lock().unwrap(), vec![expected]);
}

#[test]
fn a_negative_jitter_next_to_a_limit_stops_before_the_lifespan() {
    let recorder = Recorder::default();
    let runner = ListenerRunner::default();
    let outcome = run(
        &["--max_requests_before_restart", "10"],
        &[("MAX_REQUESTS_BEFORE_RESTART_JITTER", "-1")],
        &listener_parts(&recorder, &runner),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .contains("Invalid value for '--max_requests_before_restart_jitter': -1"),
        "{}",
        outcome.stderr
    );
    assert!(runner.seen.lock().unwrap().is_empty());
}

#[test]
fn the_gunicorn_launcher_gets_its_own_keep_alive() {
    let recorder = Recorder::default();
    let runner = ListenerRunner::default();
    let outcome = run(
        &["--run_gunicorn", "--keepalive_timeout", "30"],
        &[],
        &listener_parts(&recorder, &runner),
    );
    assert_eq!(outcome.code, ExitCode::from(0), "{}", outcome.stderr);
    let entry = backend_entry(&recorder).expect("the alternate launcher ran");
    assert!(entry.contains("keep_alive=2"), "{entry}");
}

#[test]
fn a_negative_gunicorn_limit_stops_before_the_launcher() {
    let recorder = Recorder::default();
    let runner = ListenerRunner::default();
    let outcome = run(
        &["--run_gunicorn"],
        &[("MAX_REQUESTS_BEFORE_RESTART", "-1")],
        &listener_parts(&recorder, &runner),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome.stderr.contains(
            "Invalid value for '--max_requests_before_restart': Value must be positive: -1"
        ),
        "{}",
        outcome.stderr
    );
    assert_eq!(backend_entry(&recorder), None);
}

#[test]
fn hypercorn_warns_once_that_ciphers_are_not_applied() {
    let recorder = Recorder::default();
    let runner = ListenerRunner::default();
    let outcome = run(
        &[
            "--run_hypercorn",
            "--ssl_certfile_path",
            "cert.pem",
            "--ssl_keyfile_path",
            "key.pem",
            "--ciphers",
            "ECDHE-RSA-AES256-GCM-SHA384",
        ],
        &[],
        &listener_parts(&recorder, &runner),
    );
    assert_eq!(outcome.code, ExitCode::from(0), "{}", outcome.stderr);
    assert_eq!(outcome.output.matches(HYPERCORN_CIPHERS).count(), 1);
}

#[test]
fn hypercorn_without_tls_has_no_ciphers_warning() {
    let recorder = Recorder::default();
    let runner = ListenerRunner::default();
    let outcome = run(
        &[
            "--run_hypercorn",
            "--ciphers",
            "ECDHE-RSA-AES256-GCM-SHA384",
        ],
        &[],
        &listener_parts(&recorder, &runner),
    );
    assert_eq!(outcome.code, ExitCode::from(0), "{}", outcome.stderr);
    assert!(!outcome.output.contains(HYPERCORN_CIPHERS));
}
