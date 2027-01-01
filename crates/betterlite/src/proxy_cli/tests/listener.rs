use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};
use rstest::rstest;

use super::doubles::Recorder;
use super::support::{positions, run, serving_parts};
use crate::proxy_cli::deps::ports::NativeBackend;

#[test]
fn default_launch_keeps_reload_off_and_passes_server_defaults() {
    let recorder = Recorder::default();
    let outcome = run(&[], &[], &serving_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert!(
        !outcome
            .environment
            .contains_key("LITELLM_DEV_ENV_HOT_RELOAD")
    );
    assert_eq!(recorder.listeners(), [ListenerOptions::default()]);
}

#[rstest]
#[case::large_limit("4294967296", "5", Some(RequestLimit { limit: 4_294_967_296, jitter: 5 }))]
#[case::large_jitter("1", "4294967296", Some(RequestLimit { limit: 1, jitter: 4_294_967_296 }))]
#[case::disabled("0", "5", None)]
fn gunicorn_passes_the_full_request_limit_to_the_native_server(
    #[case] limit: &str,
    #[case] jitter: &str,
    #[case] expected: Option<RequestLimit>,
) {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(NativeBackend));
    let outcome = run(
        &["--run_gunicorn", "--max_requests_before_restart", limit],
        &[
            ("MAX_REQUESTS_BEFORE_RESTART_JITTER", jitter),
            ("LIMIT_CONCURRENCY", "3"),
        ],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(
        recorder.listeners(),
        [ListenerOptions {
            keep_alive_seconds: 2,
            limit_concurrency: None,
            max_requests: expected,
            tls: None,
        }]
    );
    assert!(!outcome.output.contains("has no effect"));
}

#[test]
fn cli_overrides_environment_before_the_server_handoff() {
    let recorder = Recorder::default();
    let outcome = run(
        &[
            "--keepalive_timeout",
            "12",
            "--ssl_keyfile_path",
            "key",
            "--limit_concurrency",
            "8",
        ],
        &[
            ("KEEPALIVE_TIMEOUT", "30"),
            ("LIMIT_CONCURRENCY", "3"),
            ("MAX_REQUESTS_BEFORE_RESTART", "99"),
            ("MAX_REQUESTS_BEFORE_RESTART_JITTER", "7"),
            ("SSL_CERTFILE_PATH", "cert"),
            ("SSL_KEYFILE_PATH", "unused"),
        ],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(
        recorder.listeners(),
        [ListenerOptions {
            keep_alive_seconds: 12,
            limit_concurrency: NonZeroUsize::new(8),
            max_requests: Some(RequestLimit {
                limit: 99,
                jitter: 7
            }),
            tls: Some(TlsFiles {
                certfile: PathBuf::from("cert"),
                keyfile: PathBuf::from("key")
            }),
        }]
    );
}

#[rstest]
#[case::granian(&["--run_granian", "--max_requests_before_restart", "-1"], "is not supported by Granian")]
#[case::gunicorn(&["--run_gunicorn", "--max_requests_before_restart_jitter", "-1"], "has no effect without --max_requests_before_restart")]
fn unused_signed_flags_still_trigger_the_launch_plan_warning(
    #[case] args: &[&str],
    #[case] warning: &str,
) {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(NativeBackend));
    let outcome = run(args, &[], &parts);
    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(outcome.output.matches(warning).count(), 1);
}

#[rstest]
#[case::gunicorn(&["--run_hypercorn", "--run_gunicorn"], 2, 0)]
#[case::hypercorn(&["--run_hypercorn", "--run_granian"], 5, 1)]
#[case::granian(&["--run_granian"], 30, 0)]
#[case::uvicorn(&[], 55, 0)]
fn launchers_deliver_options_and_warn_only_for_hypercorn_tls(
    #[case] args: &[&str],
    #[case] seconds: i64,
    #[case] warnings: usize,
) {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(NativeBackend));
    let outcome = run(
        &[args, &["--ciphers", "cipher"]].concat(),
        &[
            ("KEEPALIVE_TIMEOUT", "55"),
            ("SSL_CERTFILE_PATH", "cert"),
            ("SSL_KEYFILE_PATH", "key"),
        ],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(
        outcome
            .output
            .matches("--ciphers is not applied when using --run_hypercorn.")
            .count(),
        warnings
    );
    assert_eq!(
        recorder.listeners(),
        [ListenerOptions {
            keep_alive_seconds: seconds,
            limit_concurrency: None,
            max_requests: None,
            tls: Some(TlsFiles {
                certfile: PathBuf::from("cert"),
                keyfile: PathBuf::from("key")
            }),
        }]
    );
}

#[rstest]
#[case::cert_only(&["--ssl_certfile_path", "cert", "--ciphers", "abc"])]
#[case::key_only(&["--ssl_keyfile_path", "key", "--ciphers", "abc"])]
#[case::no_ciphers(&["--ssl_certfile_path", "cert", "--ssl_keyfile_path", "key"])]
fn hypercorn_needs_both_paths_and_ciphers_to_warn(#[case] args: &[&str]) {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(NativeBackend));
    let outcome = run(&[args, &["--run_hypercorn"]].concat(), &[], &parts);
    assert_eq!(outcome.code, ExitCode::SUCCESS);
    assert!(!outcome.output.contains("--ciphers"));
}

#[rstest]
#[case::jitter(&["--max_requests_before_restart", "2", "--max_requests_before_restart_jitter", "-1"], &[], "--max_requests_before_restart_jitter")]
#[case::gunicorn(&["--run_gunicorn", "--max_requests_before_restart", "-1"], &[], "--max_requests_before_restart")]
#[case::granian_partial_tls(&["--run_granian", "--ssl_keyfile_path", "key"], &[], "Both --ssl_certfile_path and --ssl_keyfile_path")]
#[case::granian_threads(&["--run_granian", "--granian_threads", "2"], &[], "--granian_threads 2")]
#[case::granian_threads_env(&["--run_granian"], &[("GRANIAN_RUNTIME_THREADS", "3")], "--granian_threads 3")]
#[case::gunicorn_zero_limit(
    &["--run_gunicorn", "--max_requests_before_restart", "0"],
    &[("MAX_REQUESTS_BEFORE_RESTART_JITTER", "-1")],
    "--max_requests_before_restart_jitter"
)]
fn invalid_listener_settings_stop_before_startup(
    #[case] args: &[&str],
    #[case] env: &[(&str, &str)],
    #[case] flag: &str,
) {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(NativeBackend));
    let outcome = run(args, env, &parts);
    assert_eq!(outcome.code, ExitCode::FAILURE);
    assert!(outcome.stderr.contains(flag), "{}", outcome.stderr);
    assert!(!outcome.output.contains("Starting server"));
    assert!(positions(&recorder.entries(), "lifespan ").is_none());
}

#[rstest]
#[case::zero("0")]
#[case::negative("-1")]
fn invalid_concurrency_in_the_environment_is_a_usage_error(#[case] value: &str) {
    let recorder = Recorder::default();
    let outcome = run(
        &[],
        &[("LIMIT_CONCURRENCY", value)],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(2));
    assert!(outcome.stderr.contains("--limit_concurrency"));
    assert!(recorder.entries().is_empty());
}
