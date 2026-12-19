#![cfg(test)]

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::sync::PoisonError;

use async_trait::async_trait;
use axum::http::header::HOST;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_http::user_url::error::SsrfError;
use betterlite_http::user_url::error::UserUrlError;
use rstest::rstest;
use url::Url;

use super::TargetError;
use super::TargetPolicy;
use super::accept_base;
use super::authorization_header;
use super::build_target;
use super::normalize_base;
use super::validate_path;
use crate::langfuse_passthrough::UrlGuardPort;

#[derive(Clone)]
enum GuardAnswer {
    Allow(String, String),
    RefuseBlockedAddress,
}

#[derive(Default)]
struct Guard {
    answer: Mutex<Option<GuardAnswer>>,
    calls: Mutex<Vec<String>>,
}

impl Guard {
    fn allow(&self, url: &str, host: &str) {
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(GuardAnswer::Allow(url.to_owned(), host.to_owned()));
    }

    fn refuse(&self) {
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(GuardAnswer::RefuseBlockedAddress);
    }

    fn call_log(&self) -> Vec<String> {
        self.calls.lock().expect("the guard calls lock").clone()
    }
}

#[async_trait]
impl UrlGuardPort for Guard {
    async fn validate_url(&self, url: &str) -> Result<(String, String), UserUrlError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(url.to_owned());
        let answer = self
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match answer {
            Some(GuardAnswer::Allow(target, host)) => Ok((target, host)),
            Some(GuardAnswer::RefuseBlockedAddress) => {
                Err(UserUrlError::Ssrf(SsrfError::BlockedAddress {
                    address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                }))
            }
            None => Err(UserUrlError::Ssrf(SsrfError::NoHostname)),
        }
    }
}

#[rstest]
#[case::plain("api/public/projects", "/api/public/projects")]
#[case::leading_slash("/api/public", "/api/public")]
#[case::one_decode("api/public/p%20q", "/api/public/p q")]
#[case::converging_decode("api/a%2520b", "/api/a b")]
#[case::dot_inside_a_segment("api/..hidden/.config", "/api/..hidden/.config")]
fn path_keeps_a_safe_endpoint(#[case] endpoint: &str, #[case] expected: &str) {
    assert_eq!(
        validate_path(endpoint).expect("the path stays safe"),
        expected
    );
}

#[rstest]
#[case::control_character("api/%00x")]
#[case::double_encoded_control_character("api/%2500x")]
#[case::backslash("api\\public")]
#[case::encoded_backslash("api%5Cpublic")]
#[case::leading_double_slash("//evil.example/x")]
#[case::encoded_leading_double_slash("%2F%2Fevil.example/x")]
#[case::dot_segment("api/../secret")]
#[case::encoded_dot_segment("api/%2E%2E/secret")]
#[case::double_encoded_dot_segment("api/%252E%252E/secret")]
#[case::current_segment("api/./x")]
#[case::dot_alone(".")]
#[case::dot_dot_alone("..")]
fn path_rejects_an_unsafe_endpoint(#[case] endpoint: &str) {
    let error = validate_path(endpoint).expect_err("the path is unsafe");
    assert!(matches!(error, TargetError::InvalidPath));
}

#[test]
fn path_replaces_invalid_utf8_like_python_unquote() {
    assert_eq!(
        validate_path("api/%ff").expect("the path stays safe"),
        "/api/\u{fffd}"
    );
}

#[test]
fn base_url_prepends_http_to_a_bare_host() {
    let url = normalize_base("langfuse.internal:3000").expect("the host parses");
    assert_eq!(url.as_str(), "http://langfuse.internal:3000/");
}

#[test]
fn base_url_keeps_an_https_host() {
    let url = normalize_base("https://cloud.langfuse.com").expect("the host parses");
    assert_eq!(url.as_str(), "https://cloud.langfuse.com/");
}

#[test]
fn base_url_keeps_the_hosts_path() {
    let url = normalize_base("https://langfuse.internal/base").expect("the host parses");
    assert_eq!(url.as_str(), "https://langfuse.internal/base");
}

#[rstest]
#[case::user_and_password("https://user:pass@langfuse.internal")]
#[case::user_only("https://user@langfuse.internal")]
fn base_url_rejects_embedded_credentials(#[case] base: &str) {
    let error = normalize_base(base).expect_err("credentials are refused");
    assert_eq!(
        error.to_string(),
        "Langfuse host must not include credentials"
    );
}

#[test]
fn base_url_rejects_a_bad_scheme() {
    let parsed = Url::parse("ftp://langfuse.internal").expect("the URL parses");
    let error = accept_base(parsed).expect_err("the scheme is refused");
    assert_eq!(error.to_string(), "Invalid Langfuse host");
}

#[test]
fn base_url_rejects_a_url_without_a_host() {
    let parsed = Url::parse("mailto:person@langfuse.internal").expect("the URL parses");
    let error = accept_base(parsed).expect_err("the host is missing");
    assert_eq!(error.to_string(), "Invalid Langfuse host");
}

#[test]
fn base_url_reports_a_parse_error() {
    let error = normalize_base("http://[").expect_err("the host does not parse");
    assert!(error.to_string().starts_with("Invalid Langfuse host: "));
}

#[tokio::test]
async fn target_replaces_the_base_path() {
    let guard = Guard::default();
    let target = build_target(
        "api/public/projects",
        "https://langfuse.internal/base",
        TargetPolicy {
            dynamic_host_supplied: false,
            user_url_validation: false,
        },
        &guard,
    )
    .await
    .expect("the target builds");
    assert_eq!(target.url, "https://langfuse.internal/api/public/projects");
    assert!(target.headers.is_empty());
    assert!(guard.call_log().is_empty());
}

#[rstest]
#[case::literal_percent("api/a%zz", "https://langfuse.internal/api/a%25zz")]
#[case::caret("api/a^b", "https://langfuse.internal/api/a%5Eb")]
#[case::decoded_question_mark("api/a%3Fb", "https://langfuse.internal/api/a%3Fb")]
#[case::decoded_hash("api/a%23b", "https://langfuse.internal/api/a%23b")]
#[tokio::test]
async fn target_quotes_the_path(#[case] endpoint: &str, #[case] expected: &str) {
    let guard = Guard::default();
    let target = build_target(
        endpoint,
        "https://langfuse.internal",
        TargetPolicy {
            dynamic_host_supplied: false,
            user_url_validation: false,
        },
        &guard,
    )
    .await
    .expect("the target builds");
    assert_eq!(target.url, expected);
}

#[tokio::test]
async fn target_percent_encodes_the_decoded_path() {
    let guard = Guard::default();
    let target = build_target(
        "api/public/projects x",
        "https://langfuse.internal",
        TargetPolicy {
            dynamic_host_supplied: false,
            user_url_validation: false,
        },
        &guard,
    )
    .await
    .expect("the target builds");
    assert_eq!(
        target.url,
        "https://langfuse.internal/api/public/projects%20x"
    );
}

#[tokio::test]
async fn target_uses_the_guarded_url_and_host_header_for_a_dynamic_host() {
    let guard = Guard::default();
    guard.allow("http://10.0.0.7/api/public", "langfuse.internal");
    let target = build_target(
        "api/public",
        "http://langfuse.internal",
        TargetPolicy {
            dynamic_host_supplied: true,
            user_url_validation: true,
        },
        &guard,
    )
    .await
    .expect("the target builds");
    assert_eq!(target.url, "http://10.0.0.7/api/public");
    assert_eq!(
        target
            .headers
            .get(HOST)
            .expect("the host header is set")
            .to_str()
            .expect("the host header is text"),
        "langfuse.internal"
    );
    assert_eq!(
        guard.call_log(),
        vec!["http://langfuse.internal/api/public".to_owned()]
    );
}

#[tokio::test]
async fn target_skips_the_guard_when_a_dynamic_host_is_not_supplied() {
    let guard = Guard::default();
    let target = build_target(
        "api/public",
        "http://langfuse.internal",
        TargetPolicy {
            dynamic_host_supplied: false,
            user_url_validation: true,
        },
        &guard,
    )
    .await
    .expect("the target builds");
    assert_eq!(target.url, "http://langfuse.internal/api/public");
    assert!(target.headers.is_empty());
    assert!(guard.call_log().is_empty());
}

#[tokio::test]
async fn target_skips_the_guard_when_validation_is_off() {
    let guard = Guard::default();
    let target = build_target(
        "api/public",
        "http://langfuse.internal",
        TargetPolicy {
            dynamic_host_supplied: true,
            user_url_validation: false,
        },
        &guard,
    )
    .await
    .expect("the target builds");
    assert_eq!(target.url, "http://langfuse.internal/api/public");
    assert!(target.headers.is_empty());
    assert!(guard.call_log().is_empty());
}

#[tokio::test]
async fn target_reports_a_guard_refusal() {
    let guard = Guard::default();
    guard.refuse();
    let error = build_target(
        "api/public",
        "http://langfuse.internal",
        TargetPolicy {
            dynamic_host_supplied: true,
            user_url_validation: true,
        },
        &guard,
    )
    .await
    .expect_err("the guard refuses");
    assert_eq!(
        error.to_string(),
        concat!(
            "Invalid Langfuse host: URL targets a blocked address (127.0.0.1). ",
            "If this is a legitimate internal service, add the host to ",
            "`user_url_allowed_hosts` in litellm_settings."
        )
    );
    assert!(matches!(
        error,
        TargetError::Rejected(UserUrlError::Ssrf(SsrfError::BlockedAddress { .. }))
    ));
}

#[tokio::test]
async fn target_rejects_an_unsafe_path_before_the_guard_runs() {
    let guard = Guard::default();
    let error = build_target(
        "../secret",
        "http://langfuse.internal",
        TargetPolicy {
            dynamic_host_supplied: true,
            user_url_validation: true,
        },
        &guard,
    )
    .await
    .expect_err("the path is unsafe");
    assert!(matches!(error, TargetError::InvalidPath));
    assert!(guard.call_log().is_empty());
}

#[tokio::test]
async fn target_reports_a_base_that_does_not_parse() {
    let guard = Guard::default();
    let error = build_target(
        "api/public",
        "http://[",
        TargetPolicy {
            dynamic_host_supplied: false,
            user_url_validation: false,
        },
        &guard,
    )
    .await
    .expect_err("the host does not parse");
    assert!(matches!(error, TargetError::Parse { .. }));
}

#[rstest]
#[case::both_keys(Some("pk-lf"), Some("sk-lf"), "pk-lf:sk-lf")]
#[case::missing_public(None, Some("sk-lf"), "None:sk-lf")]
#[case::missing_secret(Some("pk-lf"), None, "pk-lf:None")]
#[case::both_missing(None, None, "None:None")]
fn target_authorization_header_encodes_the_langfuse_pair(
    #[case] public_key: Option<&str>,
    #[case] secret_key: Option<&str>,
    #[case] expected: &str,
) {
    let header = authorization_header(public_key, secret_key).expect("the header builds");
    let text = header.to_str().expect("the header is text");
    let encoded = text.strip_prefix("Basic ").expect("the scheme is present");
    let decoded = STANDARD.decode(encoded).expect("the value is base64");
    assert_eq!(decoded.as_slice(), expected.as_bytes());
}
