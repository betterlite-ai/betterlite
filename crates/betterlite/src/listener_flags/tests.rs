#![cfg(test)]

use std::collections::BTreeMap;
use std::iter::once;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};
use betterlite_server_ops::worker_options::Backend;
use clap::Parser as _;
use rstest::rstest;

use super::{ListenerFlags, ListenerFlagsError, listener_options};
use crate::proxy_cli::args::Cli;

fn flags(args: &[&str]) -> ListenerFlags {
    let cli = Cli::try_parse_from(once("litellm").chain(args.iter().copied())).unwrap();
    ListenerFlags::from_cli(&cli, &BTreeMap::new()).unwrap()
}

fn expected(
    seconds: i64,
    requests: Option<RequestLimit>,
    tls: Option<TlsFiles>,
) -> ListenerOptions {
    ListenerOptions {
        keep_alive_seconds: seconds,
        limit_concurrency: None,
        max_requests: requests,
        tls,
    }
}

fn files() -> TlsFiles {
    TlsFiles {
        certfile: PathBuf::from("cert.pem"),
        keyfile: PathBuf::from("key.pem"),
    }
}

const TLS: &[&str] = &[
    "--ssl_keyfile_path",
    "key.pem",
    "--ssl_certfile_path",
    "cert.pem",
];
const LIMITS: &[&str] = &[
    "--keepalive_timeout",
    "12",
    "--limit_concurrency",
    "1",
    "--max_requests_before_restart",
    "100",
    "--max_requests_before_restart_jitter",
    "10",
];

#[rstest]
#[case::defaults(&[], expected(5, None, None))]
#[case::limits(LIMITS, ListenerOptions {
    keep_alive_seconds: 12, limit_concurrency: NonZeroUsize::new(1),
    max_requests: Some(RequestLimit { limit: 100, jitter: 10 }), tls: None,
})]
#[case::zero(&["--keepalive_timeout", "0", "--max_requests_before_restart", "0"],
    expected(0, Some(RequestLimit { limit: 0, jitter: 0 }), None))]
#[case::signed(&["--keepalive_timeout", "-3", "--max_requests_before_restart", "-1"],
    expected(-3, Some(RequestLimit { limit: -1, jitter: 0 }), None))]
#[case::unpaired_jitter(&["--max_requests_before_restart_jitter", "-1"], expected(5, None, None))]
#[case::cert_only(&["--ssl_certfile_path", "cert.pem"], expected(5, None, None))]
#[case::key_only(&["--ssl_keyfile_path", "key.pem"], expected(5, None, None))]
#[case::both(TLS, expected(5, None, Some(files())))]
fn uvicorn(#[case] args: &[&str], #[case] options: ListenerOptions) {
    let parsed = flags(args);
    assert_eq!(parsed.launcher, None);
    assert_eq!(listener_options(&parsed).unwrap(), options);
}

#[rstest]
#[case::defaults(&[], None, None)]
#[case::limits(LIMITS, Some(RequestLimit { limit: 100, jitter: 10 }), None)]
#[case::first_limit(&["--max_requests_before_restart", "1"], Some(RequestLimit { limit: 1, jitter: 0 }), None)]
#[case::zero(&["--max_requests_before_restart", "0", "--max_requests_before_restart_jitter", "1"], None, None)]
#[case::unpaired_jitter(&["--max_requests_before_restart_jitter", "-1"], None, None)]
#[case::key_only(&["--ssl_keyfile_path", "key.pem"], None, None)]
#[case::both(TLS, None, Some(files()))]
#[case::before_hypercorn(&["--run_hypercorn"], None, None)]
#[case::before_granian(&["--run_granian"], None, None)]
fn gunicorn(
    #[case] args: &[&str],
    #[case] limit: Option<RequestLimit>,
    #[case] tls: Option<TlsFiles>,
) {
    let parsed = flags(&[args, &["--run_gunicorn"]].concat());
    assert_eq!(parsed.launcher, Some(Backend::Gunicorn));
    assert_eq!(listener_options(&parsed).unwrap(), expected(2, limit, tls));
}

#[rstest]
#[case::defaults(&[], None)]
#[case::limits(LIMITS, None)]
#[case::ignored_negative(&["--max_requests_before_restart", "-2", "--max_requests_before_restart_jitter", "-1"], None)]
#[case::unpaired_jitter(&["--max_requests_before_restart_jitter", "1"], None)]
#[case::cert_only(&["--ssl_certfile_path", "cert.pem"], None)]
#[case::both(TLS, Some(files()))]
#[case::before_granian(&["--run_granian"], None)]
fn hypercorn(#[case] args: &[&str], #[case] tls: Option<TlsFiles>) {
    let parsed = flags(&[args, &["--run_hypercorn"]].concat());
    assert_eq!(parsed.launcher, Some(Backend::Hypercorn));
    assert_eq!(listener_options(&parsed).unwrap(), expected(5, None, tls));
}

#[rstest]
#[case::defaults(&[], None)]
#[case::limits(LIMITS, None)]
#[case::negative_jitter(&["--max_requests_before_restart", "1", "--max_requests_before_restart_jitter", "-1"], None)]
#[case::unpaired_jitter(&["--max_requests_before_restart_jitter", "2"], None)]
#[case::key_only(&["--ssl_keyfile_path", "key.pem"], None)]
#[case::both(TLS, Some(files()))]
fn granian(#[case] args: &[&str], #[case] tls: Option<TlsFiles>) {
    let parsed = flags(&[args, &["--run_granian"]].concat());
    assert_eq!(parsed.launcher, Some(Backend::Granian));
    assert_eq!(listener_options(&parsed).unwrap(), expected(30, None, tls));
}

#[rstest]
#[case::uvicorn(&[], [" cert.pem ", "./key.pem/"], [" cert.pem ", "./key.pem/"])]
#[case::hypercorn(&["--run_hypercorn"], [" cert.pem ", "./key.pem/"], [" cert.pem ", "./key.pem/"])]
#[case::gunicorn(&["--run_gunicorn"], [" cert.pem ", "\tkey file.pem\u{a0}"], ["cert.pem", "key file.pem"])]
#[case::gunicorn_separators(&["--run_gunicorn"], ["\u{1c}cert.pem\u{1f}", " ./key.pem/ "], ["cert.pem", "./key.pem/"])]
#[case::granian(&["--run_granian"], ["./cert.pem/", "dir//./key.pem///"], ["cert.pem", "dir/key.pem"])]
#[case::granian_parent(&["--run_granian"], ["link/../cert.pem", " key.pem "], ["link/../cert.pem", " key.pem "])]
#[case::granian_roots(&["--run_granian"], ["//host//cert.pem/", "///key.pem/"], ["//host/cert.pem", "/key.pem"])]
#[case::granian_dot(&["--run_granian"], ["./.", "/key.pem"], [".", "/key.pem"])]
fn tls_paths_match_the_launcher(
    #[case] args: &[&str],
    #[case] paths: [&str; 2],
    #[case] expected_paths: [&str; 2],
) {
    let [cert, key] = paths;
    let options = ["--ssl_certfile_path", cert, "--ssl_keyfile_path", key];
    let parsed = flags(&[args, &options].concat());
    let tls = listener_options(&parsed).unwrap().tls.unwrap();
    // Path equality hides trailing separators that change how the server opens a file.
    assert_eq!(
        [tls.certfile.to_str(), tls.keyfile.to_str()],
        expected_paths.map(Some)
    );
}

#[rstest]
#[case::uvicorn(&["--max_requests_before_restart", "0", "--max_requests_before_restart_jitter", "-1"],
    ListenerFlagsError::NegativeJitter { value: -1 }, "--max_requests_before_restart_jitter")]
#[case::gunicorn_limit(&["--run_gunicorn", "--max_requests_before_restart", "-1"],
    ListenerFlagsError::NegativeGunicornSetting { flag: "--max_requests_before_restart", value: -1 }, "--max_requests_before_restart")]
#[case::gunicorn_jitter(&["--run_gunicorn", "--max_requests_before_restart", "1", "--max_requests_before_restart_jitter", "-1"],
    ListenerFlagsError::NegativeGunicornSetting { flag: "--max_requests_before_restart_jitter", value: -1 }, "--max_requests_before_restart_jitter")]
#[case::disabled_gunicorn_limit(&["--run_gunicorn", "--max_requests_before_restart", "0", "--max_requests_before_restart_jitter", "-1"],
    ListenerFlagsError::NegativeGunicornSetting { flag: "--max_requests_before_restart_jitter", value: -1 }, "--max_requests_before_restart_jitter")]
#[case::gunicorn_checks_limit_first(&["--run_gunicorn", "--max_requests_before_restart", "-1", "--max_requests_before_restart_jitter", "-2"],
    ListenerFlagsError::NegativeGunicornSetting { flag: "--max_requests_before_restart", value: -1 }, "--max_requests_before_restart")]
fn invalid_limits_name_the_flag(
    #[case] args: &[&str],
    #[case] error: ListenerFlagsError,
    #[case] option: &str,
) {
    let actual = listener_options(&flags(args)).unwrap_err();
    assert_eq!(actual, error);
    let message = actual.to_string();
    assert!(message.contains(option));
    assert!(message.contains("-1"));
}

#[test]
fn empty_environment_uses_defaults() {
    let environment = [
        "KEEPALIVE_TIMEOUT",
        "LIMIT_CONCURRENCY",
        "MAX_REQUESTS_BEFORE_RESTART",
        "MAX_REQUESTS_BEFORE_RESTART_JITTER",
        "SSL_CERTFILE_PATH",
        "SSL_KEYFILE_PATH",
    ]
    .map(|name| (name.to_owned(), String::new()));
    let cli = Cli::try_parse_from(["litellm"]).unwrap();
    let parsed = ListenerFlags::from_cli(&cli, &BTreeMap::from(environment)).unwrap();
    assert_eq!(
        listener_options(&parsed).unwrap(),
        ListenerOptions::default()
    );
}
