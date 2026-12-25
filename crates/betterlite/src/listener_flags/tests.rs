#![cfg(test)]

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};
use betterlite_server_ops::worker_options::Backend;
use rstest::rstest;

use super::{JITTER_FLAG, LIMIT_FLAG, ListenerFlags, ListenerFlagsError, listener_options};
use crate::proxy_cli::listener::parse;

const CERTFILE: &str = "/etc/betterlite/tls/proxy.crt";
const KEYFILE: &str = "/etc/betterlite/tls/proxy.key";

const NO_FLAGS: ListenerFlags = ListenerFlags {
    launcher: None,
    keepalive_timeout: None,
    limit_concurrency: None,
    max_requests_before_restart: None,
    max_requests_jitter: None,
    ssl_certfile_path: None,
    ssl_keyfile_path: None,
};

fn request_flags(
    launcher: Option<Backend>,
    limit: Option<i64>,
    jitter: Option<i64>,
) -> ListenerFlags {
    ListenerFlags {
        launcher,
        max_requests_before_restart: limit,
        max_requests_jitter: jitter,
        ..NO_FLAGS
    }
}

#[rstest]
#[case::defaults(None, None, 5, None)]
#[case::keepalive_flag(Some(12), None, 12, None)]
#[case::zero_keepalive(Some(0), None, 0, None)]
#[case::concurrency(None, NonZeroUsize::new(8), 5, NonZeroUsize::new(8))]
fn uvicorn_takes_the_keep_alive_and_the_concurrency_limit(
    #[case] keepalive_timeout: Option<i64>,
    #[case] limit_concurrency: Option<NonZeroUsize>,
    #[case] keep_alive_seconds: i64,
    #[case] expected_concurrency: Option<NonZeroUsize>,
) {
    let flags = ListenerFlags {
        keepalive_timeout,
        limit_concurrency,
        ..NO_FLAGS
    };
    let expected = ListenerOptions {
        keep_alive_seconds,
        limit_concurrency: expected_concurrency,
        max_requests: None,
        tls: None,
    };
    assert_eq!(listener_options(&flags), Ok(expected));
}

#[rstest]
#[case::no_limit(None, None, None)]
#[case::limit_with_jitter(Some(100), Some(10), Some(RequestLimit { limit: 100, jitter: 10 }))]
#[case::limit_without_jitter(Some(100), None, Some(RequestLimit { limit: 100, jitter: 0 }))]
#[case::zero_limit(Some(0), None, Some(RequestLimit { limit: 0, jitter: 0 }))]
#[case::negative_limit(Some(-1), Some(2), Some(RequestLimit { limit: -1, jitter: 2 }))]
#[case::jitter_without_limit(None, Some(10), None)]
#[case::negative_jitter_without_limit(None, Some(-3), None)]
fn uvicorn_applies_the_jitter_only_next_to_a_limit(
    #[case] limit: Option<i64>,
    #[case] jitter: Option<i64>,
    #[case] expected: Option<RequestLimit>,
) {
    let options = listener_options(&request_flags(None, limit, jitter)).unwrap();
    assert_eq!(options.max_requests, expected);
}

#[test]
fn uvicorn_refuses_a_negative_jitter_next_to_a_limit() {
    let error = listener_options(&request_flags(None, Some(100), Some(-1))).unwrap_err();
    assert_eq!(error, ListenerFlagsError::NegativeJitter { value: -1 });
    assert!(error.to_string().contains(JITTER_FLAG), "{error}");
}

#[rstest]
#[case::no_limit(None, None, None)]
#[case::zero_limit(Some(0), None, None)]
#[case::zero_limit_with_jitter(Some(0), Some(5), None)]
#[case::limit_with_jitter(Some(100), Some(10), Some(RequestLimit { limit: 100, jitter: 10 }))]
#[case::limit_without_jitter(Some(100), None, Some(RequestLimit { limit: 100, jitter: 0 }))]
#[case::jitter_without_limit(None, Some(10), None)]
#[case::negative_jitter_without_limit(None, Some(-3), None)]
fn gunicorn_follows_its_own_request_limit(
    #[case] limit: Option<i64>,
    #[case] jitter: Option<i64>,
    #[case] expected: Option<RequestLimit>,
) {
    let flags = request_flags(Some(Backend::Gunicorn), limit, jitter);
    assert_eq!(listener_options(&flags).unwrap().max_requests, expected);
}

#[rstest]
#[case::negative_limit(Some(-1), None, LIMIT_FLAG, -1)]
#[case::negative_jitter(Some(100), Some(-2), JITTER_FLAG, -2)]
#[case::negative_jitter_next_to_zero(Some(0), Some(-2), JITTER_FLAG, -2)]
#[case::limit_checked_first(Some(-1), Some(-2), LIMIT_FLAG, -1)]
fn gunicorn_refuses_negative_settings(
    #[case] limit: Option<i64>,
    #[case] jitter: Option<i64>,
    #[case] flag: &'static str,
    #[case] value: i64,
) {
    let error =
        listener_options(&request_flags(Some(Backend::Gunicorn), limit, jitter)).unwrap_err();
    assert_eq!(
        error,
        ListenerFlagsError::NegativeGunicornSetting { flag, value }
    );
    assert_eq!(
        error.to_string(),
        format!("Invalid value for '{flag}': Value must be positive: {value}")
    );
}

#[rstest]
#[case::gunicorn(Backend::Gunicorn, 2)]
#[case::hypercorn(Backend::Hypercorn, 5)]
#[case::granian(Backend::Granian, 30)]
fn alternate_launchers_keep_their_own_keep_alive(
    #[case] backend: Backend,
    #[case] keep_alive_seconds: i64,
) {
    let flags = ListenerFlags {
        launcher: Some(backend),
        keepalive_timeout: Some(12),
        limit_concurrency: NonZeroUsize::new(8),
        ..NO_FLAGS
    };
    let expected = ListenerOptions {
        keep_alive_seconds,
        limit_concurrency: None,
        max_requests: None,
        tls: None,
    };
    assert_eq!(listener_options(&flags), Ok(expected));
}

#[rstest]
#[case::hypercorn(Backend::Hypercorn)]
#[case::granian(Backend::Granian)]
fn hypercorn_and_granian_get_no_request_limit(#[case] backend: Backend) {
    let flags = request_flags(Some(backend), Some(100), Some(10));
    assert_eq!(listener_options(&flags).unwrap().max_requests, None);
}

#[rstest]
#[case::uvicorn_certfile_only(None, Some(CERTFILE), None, false)]
#[case::uvicorn_keyfile_only(None, None, Some(KEYFILE), false)]
#[case::uvicorn_both(None, Some(CERTFILE), Some(KEYFILE), true)]
#[case::gunicorn_certfile_only(Some(Backend::Gunicorn), Some(CERTFILE), None, false)]
#[case::gunicorn_both(Some(Backend::Gunicorn), Some(CERTFILE), Some(KEYFILE), true)]
#[case::hypercorn_keyfile_only(Some(Backend::Hypercorn), None, Some(KEYFILE), false)]
#[case::hypercorn_both(Some(Backend::Hypercorn), Some(CERTFILE), Some(KEYFILE), true)]
#[case::granian_both(Some(Backend::Granian), Some(CERTFILE), Some(KEYFILE), true)]
fn tls_needs_both_paths(
    #[case] launcher: Option<Backend>,
    #[case] certfile: Option<&str>,
    #[case] keyfile: Option<&str>,
    #[case] served: bool,
) {
    let flags = ListenerFlags {
        launcher,
        ssl_certfile_path: certfile.map(PathBuf::from),
        ssl_keyfile_path: keyfile.map(PathBuf::from),
        ..NO_FLAGS
    };
    let expected = served.then(|| TlsFiles {
        certfile: PathBuf::from(CERTFILE),
        keyfile: PathBuf::from(KEYFILE),
    });
    assert_eq!(listener_options(&flags).unwrap().tls, expected);
}

#[rstest]
#[case::uvicorn(&[], None)]
#[case::gunicorn_before_hypercorn(&["--run_hypercorn", "--run_gunicorn"], Some(Backend::Gunicorn))]
#[case::gunicorn_before_granian(&["--run_granian", "--run_gunicorn"], Some(Backend::Gunicorn))]
#[case::hypercorn_before_granian(&["--run_granian", "--run_hypercorn"], Some(Backend::Hypercorn))]
#[case::granian_alone(&["--run_granian"], Some(Backend::Granian))]
fn the_launcher_follows_run_server_order(#[case] args: &[&str], #[case] launcher: Option<Backend>) {
    let arguments: Vec<String> = args.iter().map(|arg| String::from(*arg)).collect();
    let flags = parse(&arguments, &BTreeMap::new()).unwrap();
    assert_eq!(flags.launcher, launcher);
}

#[test]
fn parsed_flags_take_their_env_fallbacks() {
    let environment = BTreeMap::from([
        ("KEEPALIVE_TIMEOUT".to_owned(), "30".to_owned()),
        ("LIMIT_CONCURRENCY".to_owned(), "8".to_owned()),
        ("MAX_REQUESTS_BEFORE_RESTART".to_owned(), "100".to_owned()),
        (
            "MAX_REQUESTS_BEFORE_RESTART_JITTER".to_owned(),
            "10".to_owned(),
        ),
        ("SSL_CERTFILE_PATH".to_owned(), CERTFILE.to_owned()),
        ("SSL_KEYFILE_PATH".to_owned(), KEYFILE.to_owned()),
    ]);
    let arguments = vec!["--keepalive_timeout".to_owned(), "12".to_owned()];
    let expected = ListenerFlags {
        launcher: None,
        keepalive_timeout: Some(12),
        limit_concurrency: NonZeroUsize::new(8),
        max_requests_before_restart: Some(100),
        max_requests_jitter: Some(10),
        ssl_certfile_path: Some(PathBuf::from(CERTFILE)),
        ssl_keyfile_path: Some(PathBuf::from(KEYFILE)),
    };
    assert_eq!(parse(&arguments, &environment).unwrap(), expected);
}

#[rstest]
#[case::zero("0")]
#[case::negative("-4")]
fn a_concurrency_limit_below_one_is_a_usage_error(#[case] value: &str) {
    let environment = BTreeMap::from([("LIMIT_CONCURRENCY".to_owned(), value.to_owned())]);
    let error = parse(&[], &environment).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("Invalid value for '--limit_concurrency': {value} is not in the range x>=1")
    );
}
