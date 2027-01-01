#![cfg(test)]

use std::fs;
use std::io;
use std::iter::repeat_with;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_http::proxy::limits::read_bounded;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{UpstreamResponse, base_builder};
use futures_util::future::join;
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretSlice, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tracing::Level;
use tracing::subscriber::{set_default, with_default};
use tracing_subscriber::layer::SubscriberExt as _;

use crate::azure_client_secret::transport::{Clock, HttpReply};
use crate::azure_username_password::provider::UsernamePasswordProvider;
use crate::azure_username_password::record::RecordError;
use crate::azure_username_password::token::{PasswordTokenError, request_token};
use crate::azure_username_password::transport::{
    GrantReply, HttpRequest, ReplyError, Transport, retry_delay, retry_post,
};
use crate::azure_username_password::{Throttle, UsernamePasswordError};

use fixture::{
    CLIENT, Fixture, FixtureTransport, HOST, Reply, USERNAME, form_map, input, input_for, openid,
    scope_set, token,
};
use logs::Capture;
use scenarios::token_body;

mod fixture;
mod grant;
mod logs;
mod realm;
mod scenarios;

#[rstest]
#[case::managed_accounts_proceed(realm::managed_accounts_proceed)]
#[case::federated_account_is_refused(realm::federated_account_is_refused)]
#[case::realm_failures_stop_the_grant(realm::realm_failures_stop_the_grant)]
fn azure_username_password_realm_discovery(#[case] scenario: fn()) {
    scenario();
}

#[rstest]
#[case::password_grant_form(scenarios::password_grant_form)]
#[case::default_tenant(scenarios::default_tenant)]
#[case::invalid_grant(scenarios::invalid_grant)]
#[case::token_response(scenarios::token_response)]
#[case::username_debug_warning(scenarios::username_debug_warning)]
#[case::username_constructor_failure(scenarios::username_constructor_failure)]
#[case::password_scope_decoration(scenarios::password_scope_decoration)]
fn azure_username_password_cases(#[case] scenario: fn()) {
    scenario();
}

fn identity_body(token: &str) -> String {
    format!(
        r#"{{"access_token":"{token}","expires_in":3600,"id_token_claims":{{"aud":"client","iss":"https://login.microsoftonline.com/tenant/v2.0","sub":"subject","tid":"tenant","preferred_username":"user@example.com"}},"client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9"}}"#
    )
}

fn assert_identity(
    request: &HttpRequest,
    client: &str,
    username: &str,
    password: &str,
    scope: &str,
) {
    let form = form_map(request);
    assert_eq!(form.get("client_id").map(String::as_str), Some(client));
    assert_eq!(form.get("username").map(String::as_str), Some(username));
    assert_eq!(form.get("password").map(String::as_str), Some(password));
    assert!(
        scope_set(request).iter().any(|entry| entry == scope),
        "{scope}"
    );
}

#[test]
fn azure_username_password_credential_identity_isolation() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        token(&identity_body("token-one")),
        openid(HOST),
        token(&identity_body("token-two")),
    ]);
    let first = identity(&fixture, "one");
    let second = identity(&fixture, "two");
    assert_eq!(first.token().unwrap().token.expose_secret(), "token-one");
    assert_eq!(second.token().unwrap().token.expose_secret(), "token-two");
    let posts = fixture.transport.posts();
    assert_eq!(posts.len(), 2);
    assert_identity(
        &posts[0],
        "client-one",
        "user-one",
        "password-one",
        "scope-one",
    );
    assert_identity(
        &posts[1],
        "client-two",
        "user-two",
        "password-two",
        "scope-two",
    );
    assert_ne!(posts[0].form, posts[1].form);
}

fn identity(fixture: &Fixture, word: &str) -> UsernamePasswordProvider {
    fixture
        .provider(&input(
            &format!("client-{word}"),
            &format!("user-{word}"),
            &format!("password-{word}"),
            Some(&format!("scope-{word}")),
        ))
        .unwrap()
}

#[test]
fn azure_username_password_secret_safe_failure() {
    let secret = "fixture-secret-value";
    failure_path_is_safe(secret);
    token_and_reply_debug_redact(secret);
}

fn failure_path_is_safe(secret: &str) {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(
            400,
            "/oauth2/v2.0/token",
            r#"{"error":"invalid_grant","error_description":"wrong password"}"#,
        ),
    ]);
    let provider = fixture
        .provider(&input_for(USERNAME, secret, None))
        .unwrap();
    let provider_debug = format!("{provider:?}");
    assert!(provider_debug.starts_with("UsernamePasswordProvider"));
    assert!(provider_debug.contains(CLIENT));
    assert!(provider_debug.contains(HOST));
    assert!(!provider_debug.contains(secret));
    assert!(!provider_debug.contains(USERNAME));
    let error = provider.token().unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains(secret));
    let request = fixture.transport.posts().remove(0);
    let debug = format!("{request:?}");
    assert!(!debug.contains(secret));
    assert!(debug.contains("[redacted]"));
}

fn token_and_reply_debug_redact(secret: &str) {
    let successful = Fixture::new(vec![openid(HOST), token(&token_body())]);
    let access = successful
        .provider(&input_for(USERNAME, secret, None))
        .unwrap()
        .token()
        .unwrap();
    assert_eq!(access.token.expose_secret(), "tok-1");
    let token_debug = format!("{access:?}");
    assert!(!token_debug.contains("tok-1"));
    assert!(token_debug.contains("[REDACTED]"));
    let reply = HttpReply {
        status: 200,
        body: SecretString::from("fixture-token"),
    };
    let reply_debug = format!("{reply:?}");
    assert!(!reply_debug.contains("fixture-token"));
    assert!(reply_debug.contains("[REDACTED]"));
}

#[test]
fn replays_the_azure_username_password_corpus() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/azure_username_password");
    let mut replayed = 0_usize;
    fs::read_dir(corpus)
        .unwrap()
        .try_for_each(|entry| {
            let path = entry?.path();
            let bytes = fs::read(&path)?;
            let name = path.file_name().unwrap().to_str().unwrap();
            let reply = GrantReply {
                retry_after: None,
                status: 200,
                content_type: None,
                body: SecretSlice::from(bytes),
            };
            let decoded = reply.decode(CLIENT, fixture::NOW);
            match name.split('_').nth(1).unwrap() {
                "ok" => {
                    decoded.unwrap();
                }
                "bad" => {
                    decoded.unwrap_err();
                }
                _ => replay_header(name, reply.body.expose_secret()),
            }
            replayed = replayed.checked_add(1).unwrap();
            Ok::<(), io::Error>(())
        })
        .unwrap();
    assert!(replayed > 0_usize);
}

fn rejection_cause(
    error: UsernamePasswordError,
    expected_status: u16,
    expected_media: Option<&str>,
) -> ReplyError {
    let UsernamePasswordError::Authentication {
        status,
        sdk_status: None,
        source: PasswordTokenError::RejectedReply { media_type, source },
    } = error
    else {
        panic!("expected a rejected grant reply");
    };
    assert_eq!(status, expected_status);
    assert_eq!(media_type.as_deref(), expected_media);
    source
}

fn replay_header(name: &str, bytes: &[u8]) {
    let header = str::from_utf8(bytes).unwrap();
    let mut reply = GrantReply {
        retry_after: None,
        status: 403,
        content_type: Some(header.to_owned()),
        body: SecretSlice::from(br#"{"error":"invalid_grant"}"#.to_vec()),
    };
    if let Some(ttl) = name.strip_prefix("throttle_") {
        reply.retry_after = reply.content_type.take();
        assert_eq!(
            reply.throttle_seconds().unwrap(),
            ttl.parse::<i64>().unwrap()
        );
        return;
    }
    let rejection = reply.decode(CLIENT, fixture::NOW).unwrap_err();
    if name.starts_with("media_json_") {
        assert!(matches!(
            rejection,
            UsernamePasswordError::Authentication {
                status: 403,
                sdk_status: Some(403),
                source: PasswordTokenError::OAuth { code: Some(code), .. },
            } if code == "invalid_grant"
        ));
    } else {
        let cause = rejection_cause(rejection, 403, Some(header));
        if name.starts_with("media_text_") {
            assert!(matches!(cause, ReplyError::NonJson));
        } else {
            assert!(matches!(cause, ReplyError::UnsupportedMediaType));
        }
    }
}

const BACKOFF: Duration = Duration::from_millis(1600);

#[rstest]
#[case::trailing_separator("1_", None)]
#[case::double_separator("0__1", None)]
#[case::exponent_signs("1e-+1", None)]
#[case::leading_separator("_1", None)]
#[case::fraction_separator("1._5", None)]
#[case::exponent_separator("1_e2", None)]
#[case::leading_point(".5", Some(Duration::from_millis(500)))]
#[case::trailing_point("1.", Some(Duration::from_secs(1)))]
#[case::exponent("1e-1", Some(Duration::from_millis(100)))]
#[case::positive_exponent("1e1", Some(Duration::from_secs(10)))]
#[case::separator("1_0", Some(Duration::from_secs(10)))]
#[case::signed_fraction(" +.1_5E+0_1 ", Some(Duration::from_millis(1500)))]
#[case::seconds("5", Some(Duration::from_secs(5)))]
#[case::fraction("1.5", Some(Duration::from_millis(1500)))]
#[case::negative("-1", Some(BACKOFF))]
#[case::infinity("inf", Some(Duration::MAX))]
#[case::signed_infinity("+InFiNiTy", Some(Duration::MAX))]
#[case::negative_infinity("-Infinity", Some(BACKOFF))]
#[case::nan("nan", Some(BACKOFF))]
#[case::signed_nan("-NaN", Some(BACKOFF))]
#[case::tiny("1e-29", Some(Duration::ZERO))]
#[case::underflow("1e-999", Some(BACKOFF))]
#[case::below_midpoint("2e-324", Some(BACKOFF))]
#[case::above_midpoint("3e-324", Some(Duration::ZERO))]
#[case::huge_negative_power("1e-9999999999999999999999", Some(BACKOFF))]
#[case::huge_positive_power("1e9999999999999999999999", Some(Duration::MAX))]
#[case::negative_overflow("-1e999", Some(BACKOFF))]
#[case::negative_invalid("-1e_1", None)]
#[case::invalid_infinity("inf_1", None)]
#[case::overflow("1e999", Some(Duration::MAX))]
#[case::zero_exponent("0e999", Some(BACKOFF))]
#[case::balanced("1000000000000000000000000000000e-30", Some(Duration::from_secs(1)))]
#[case::precise(
    "9007199254740995e-9",
    Some(Duration::from_nanos(0x0020_0000_0000_0003))
)]
#[case::large("20000000000.125", Some(Duration::new(20_000_000_000, 125_000_000)))]
#[case::nanosecond_rounding("1.6e-9", Some(Duration::from_nanos(2)))]
#[case::exponent_missing_digits("1e+", None)]
#[case::exponent_leading_separator("1e_1", None)]
#[case::exponent_trailing_separator("1e1_", None)]
#[case::repeated_sign("-+.5", None)]
#[case::double_point("1.2.3", None)]
#[case::at_cutoff("2.4703282292062327208828439643e-324", Some(BACKOFF))]
#[case::past_cutoff("2.4703282292062327208828439644e-324", Some(Duration::ZERO))]
#[case::long_underflow(&format!("0.{}1e-9223372036854775808", "0".repeat(325)), Some(BACKOFF))]
#[case::signed_zero("-0.00e+3", Some(BACKOFF))]
#[case::carry("0.9999999996", Some(Duration::from_secs(1)))]
#[case::last_second("18446744073709551615.5", Some(Duration::new(u64::MAX, 500_000_000)))]
#[case::beyond_duration("18446744073709551616", Some(Duration::MAX))]
fn azure_retry_after(#[case] raw: &str, #[case] expected: Option<Duration>) {
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_str(raw).unwrap());
    let result = retry_delay(429, &headers, Duration::ZERO, BACKOFF, |_| None);
    if let Some(wait) = expected {
        assert_eq!(result.unwrap(), Some(wait));
    } else {
        let cause = rejection_cause(result.unwrap_err(), 429, None);
        assert!(matches!(cause, ReplyError::RetryAfter));
    }
}

#[rstest]
#[case::precise("9007199254740995e-6", Duration::from_nanos(0x0020_0000_0000_0003))]
#[case::fraction("1.234567", Duration::from_nanos(1_234_567))]
#[case::tiny("1e-29", Duration::ZERO)]
#[case::underflow("2e-321", BACKOFF)]
#[case::subnormal("3e-321", Duration::ZERO)]
#[case::overflow("1e999", Duration::MAX)]
#[case::at_cutoff("2.4727985574354389536037268083e-321", BACKOFF)]
#[case::past_cutoff("2.4727985574354389536037268084e-321", Duration::ZERO)]
#[case::double_rounding("2.471e-321", BACKOFF)]
fn fractional_retry_milliseconds(#[case] raw: &'static str, #[case] expected: Duration) {
    let mut headers = HeaderMap::new();
    headers.insert("retry-after-ms", HeaderValue::from_static(raw));
    let delay = retry_delay(429, &headers, Duration::ZERO, BACKOFF, |_| None).unwrap();
    assert_eq!(delay, Some(expected));
}

#[derive(Debug, Clone, Copy)]
enum Attempt {
    Throttled,
    Connect,
    ConnectTimeout,
    Deadline,
    Request,
    Read,
    Closed,
}

fn attempt(step: Option<Attempt>) -> io::Result<UpstreamResponse> {
    let cause = || {
        base_builder()
            .build()
            .unwrap()
            .get("invalid url")
            .build()
            .unwrap_err()
    };
    let failure = match step {
        Some(Attempt::Connect) => TransportError::Connect(cause()),
        Some(Attempt::ConnectTimeout) => TransportError::ConnectTimeout(cause()),
        Some(Attempt::Deadline) => TransportError::Deadline(cause()),
        Some(Attempt::Request) => TransportError::Request(cause()),
        Some(Attempt::Read) => TransportError::Body(cause()),
        Some(Attempt::Closed) => TransportError::Closed,
        Some(Attempt::Throttled) | None => {
            return Ok(UpstreamResponse {
                status: if step.is_some() { 429 } else { 200 },
                headers: HeaderMap::new(),
                body: token_body().into_bytes(),
            });
        }
    };
    Err(io::Error::other(failure))
}

#[rstest]
#[case::throttle_then_connect(&[Attempt::Throttled, Attempt::Connect], &[0, 1600])]
#[case::separate_budgets(
    &[
        Attempt::Throttled,
        Attempt::Connect,
        Attempt::Read,
        Attempt::ConnectTimeout,
        Attempt::Request,
        Attempt::Connect,
        Attempt::Deadline,
        Attempt::Throttled,
        Attempt::Throttled,
    ],
    &[0, 1600, 3200, 6400, 12_800, 25_600, 51_200, 102_400, 120_000]
)]
fn retry_after_transport_failure(#[case] steps: &[Attempt], #[case] expected: &[u128]) {
    let fixture = Fixture::new(Vec::new());
    let mut replies = steps.iter().copied();
    let waits = Mutex::new(Vec::new());
    let mut count = 0_usize;
    let reply = retry_post(
        &*fixture.clock,
        |_| None,
        Duration::from_secs(600),
        &mut |_| {
            count = count.checked_add(1).unwrap();
            attempt(replies.next())
        },
        &|delay| waits.lock().unwrap().push(delay.as_millis()),
    )
    .unwrap();
    assert_eq!(count, steps.len().checked_add(1).unwrap());
    assert_eq!(waits.into_inner().unwrap(), expected);
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply
            .decode(CLIENT, fixture::NOW)
            .unwrap()
            .access_token
            .expose_secret(),
        "tok-1"
    );
}

#[rstest]
#[case::connection(Attempt::Connect, 4)]
#[case::connect_timeout(Attempt::ConnectTimeout, 4)]
#[case::request(Attempt::Request, 4)]
#[case::deadline(Attempt::Deadline, 4)]
#[case::read(Attempt::Read, 4)]
#[case::closed(Attempt::Closed, 1)]
fn transport_retry_limit(#[case] step: Attempt, #[case] expected: usize) {
    let fixture = Fixture::new(Vec::new());
    let mut attempts = 0_usize;
    let error = retry_post(
        &*fixture.clock,
        |_| None,
        Duration::from_secs(30),
        &mut |_| {
            attempts = attempts.checked_add(1).unwrap();
            attempt((attempts <= expected).then_some(step))
        },
        &|_| {},
    )
    .unwrap_err();
    assert_eq!(attempts, expected);
    assert!(matches!(error, UsernamePasswordError::Transport { source }
        if source.get_ref().unwrap().is::<TransportError>()));
}

type RetrySleep = dyn Fn(&dyn Clock, Duration) + Send + Sync;

struct ThrottledEndpoint {
    transport: Arc<FixtureTransport>,
    delay: &'static str,
    sleep: Box<RetrySleep>,
}

impl Transport for ThrottledEndpoint {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        self.transport.send(request)
    }

    fn send_grant(
        &self,
        post: &HttpRequest,
        clock: &dyn Clock,
    ) -> Result<GrantReply, UsernamePasswordError> {
        retry_post(
            clock,
            |_| None,
            Duration::from_secs(20_000),
            &mut |_| {
                let response = self.send(post)?;
                let mut headers = HeaderMap::new();
                headers.insert("content-type", HeaderValue::from_static("application/json"));
                if matches!(response.status, 200 | 429) {
                    headers.insert("retry-after", HeaderValue::from_static(self.delay));
                }
                Ok(UpstreamResponse {
                    status: response.status,
                    headers,
                    body: response.body.expose_secret().as_bytes().to_vec(),
                })
            },
            &|delay| (self.sleep)(clock, delay),
        )
    }
}

#[rstest]
#[case::integer("2", 2)]
#[case::separator("1_0", 10)]
#[case::negative("-1", 0)]
#[case::clamped("3601", 3600)]
#[case::fraction(".5", 60)]
#[case::zero("0", 0)]
#[case::negative_overflow("-9999999999999999999999999999999", 0)]
fn terminal_throttle(#[case] delay: &'static str, #[case] seconds: i64) {
    let denial = Reply::status(429, "/oauth2/v2.0/token", r#"{"error":"slow_down"}"#);
    let mut replies = vec![openid(HOST)];
    replies.extend([denial.clone(), denial.clone(), denial]);
    replies.push(Reply::status(
        429,
        "/oauth2/v2.0/token",
        r#"{"error":"last_reply"}"#,
    ));
    replies.push(token(&token_body()));
    let fixture = Fixture::new(replies);
    let endpoint = ThrottledEndpoint {
        transport: Arc::clone(&fixture.transport),
        delay,
        sleep: Box::new(|_, _| {}),
    };
    let clock = Arc::clone(&fixture.clock);
    let credential = UsernamePasswordProvider::new(
        &input_for(USERNAME, "password", None),
        None,
        Arc::new(endpoint),
        clock,
    )
    .unwrap();
    let first = credential.token().unwrap_err();
    assert_eq!(first.wire_status(), Some(429));
    assert!(first.to_string().contains("last_reply"));
    let sent = fixture.transport.requests();
    assert_eq!(fixture.transport.posts().len(), 4);
    let expiry = fixture::NOW.checked_add(seconds).unwrap();
    if seconds > 0 {
        fixture.clock.set(expiry.checked_sub(1).unwrap());
        let cached = credential.token().unwrap_err();
        assert_eq!(cached.to_string(), first.to_string());
        assert_eq!(cached.wire_status(), Some(429));
        assert_eq!(fixture.transport.requests(), sent);
    }
    fixture.clock.set(expiry);
    assert_eq!(credential.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.posts().len(), 5);
}

#[rstest]
#[case::throttled(429, 60)]
#[case::service(500, 60)]
#[case::client(499, 0)]
#[case::bad_request(400, 60)]
#[case::forbidden(403, 0)]
fn default_throttle(#[case] status: u16, #[case] seconds: i64) {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(status, "/oauth2/v2.0/token", "{}"),
        token(&token_body()),
    ]);
    let credential = fixture
        .provider(&input_for(USERNAME, "password", None))
        .unwrap();
    assert_eq!(credential.token().unwrap_err().wire_status(), Some(status));
    let expiry = fixture::NOW.checked_add(seconds).unwrap();
    if seconds > 0 {
        fixture.clock.set(expiry.checked_sub(1).unwrap());
        assert_eq!(credential.token().unwrap_err().wire_status(), Some(status));
    }
    fixture.clock.set(expiry);
    assert_eq!(credential.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.posts().len(), 2);
}

#[test]
fn malformed_grant_is_not_cached() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(400, "/oauth2/v2.0/token", "{"),
        token(&token_body()),
    ]);
    let endpoint = ThrottledEndpoint {
        transport: Arc::clone(&fixture.transport),
        delay: "0",
        sleep: Box::new(|_, _| {}),
    };
    let clock = Arc::clone(&fixture.clock);
    let credential = UsernamePasswordProvider::new(
        &input_for(USERNAME, "password", None),
        None,
        Arc::new(endpoint),
        clock,
    )
    .unwrap();
    let failure = credential.token().unwrap_err();
    let cause = rejection_cause(failure, 400, Some("application/json"));
    assert!(matches!(cause, ReplyError::Json(_)));
    assert_eq!(credential.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.posts().len(), 2);
}

#[rstest]
#[case::scope(HOST, CLIENT, USERNAME, "password", "scope-two")]
#[case::endpoint("other.example", CLIENT, USERNAME, "password", "scope-one")]
#[case::client(HOST, "another", USERNAME, "password", "scope-one")]
#[case::user(HOST, CLIENT, "another", "password", "scope-one")]
#[case::password(HOST, CLIENT, USERNAME, "changed", "scope-one")]
fn throttle_grant_key(
    #[case] host: &str,
    #[case] client: &str,
    #[case] user: &str,
    #[case] password: &str,
    #[case] scope: &str,
) {
    let fixture = Fixture::new(vec![
        token(&token_body()),
        token(&scenarios::second_token_body()),
    ]);
    let endpoint = ThrottledEndpoint {
        transport: Arc::clone(&fixture.transport),
        delay: "30",
        sleep: Box::new(|_, _| {}),
    };
    let mut throttle = Throttle::default();
    let mut fetch = |instance, credentials| {
        let mut authority = grant::authority();
        authority.token_endpoint = fixture::token_url(instance);
        request_token(
            &endpoint,
            &*fixture.clock,
            &authority,
            credentials,
            &mut throttle,
        )
        .unwrap()
    };
    let first = input_for(USERNAME, "password", Some("scope-one"));
    let second = input(client, user, password, Some(scope));
    assert_eq!(fetch(HOST, &first).access_token.expose_secret(), "tok-1");
    assert_eq!(fetch(HOST, &first).access_token.expose_secret(), "tok-1");
    assert_eq!(fetch(host, &second).access_token.expose_secret(), "tok-2");
    assert_eq!(fetch(HOST, &first).access_token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.posts().len(), 2);
    assert_eq!(
        fixture.transport.requests().len(),
        if user == USERNAME { 3 } else { 4 }
    );
}

#[test]
fn expired_throttle_stays_evicted() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(429, "/oauth2/v2.0/token", "{}"),
        Reply::failure("/oauth2/v2.0/token"),
        token(&token_body()),
    ]);
    let credential = fixture
        .provider(&input_for(USERNAME, "password", None))
        .unwrap();
    assert_eq!(credential.token().unwrap_err().wire_status(), Some(429));
    fixture.clock.set(fixture::NOW + 60);
    assert!(matches!(
        credential.token(),
        Err(UsernamePasswordError::Transport { .. })
    ));
    fixture.clock.set(fixture::NOW + 1);
    assert_eq!(credential.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.posts().len(), 3);
}

#[test]
fn throttle_scope_and_rollback() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        openid(HOST),
        Reply::status(429, "/oauth2/v2.0/token", "{}"),
        token(&token_body()),
        token(&scenarios::second_token_body()),
    ]);
    let first = fixture
        .provider(&input_for(USERNAME, "password", None))
        .unwrap();
    let second = fixture
        .provider(&input_for("another", "password", None))
        .unwrap();
    assert_eq!(first.token().unwrap_err().wire_status(), Some(429));
    assert_eq!(second.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(first.token().unwrap_err().wire_status(), Some(429));
    assert_eq!(fixture.transport.posts().len(), 2);
    fixture.clock.set(fixture::NOW - 1);
    assert_eq!(first.token().unwrap().token.expose_secret(), "tok-2");
    assert_eq!(fixture.transport.posts().len(), 3);
}

struct RetryClock(Mutex<Instant>);

impl RetryClock {
    fn advance(&self, delta: Duration) {
        let mut current = self.0.lock().unwrap();
        *current = current.checked_add(delta).unwrap();
    }
}

impl Clock for RetryClock {
    fn now_unix_seconds(&self) -> i64 {
        fixture::NOW
    }

    fn monotonic(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

#[rstest]
#[case::cumulative(4000, [4000, 3900, 2200])]
#[case::exact_limit(5100, [5100, 5000, 3300])]
fn transport_retry_deadline(#[case] timeout: u64, #[case] expected: [u128; 3]) {
    let clock = RetryClock(Mutex::new(Instant::now()));
    let mut remaining = Vec::new();
    let waits = Mutex::new(Vec::new());
    let error = retry_post(
        &clock,
        |_| None,
        Duration::from_millis(timeout),
        &mut |left| {
            remaining.push(left.as_millis());
            clock.advance(Duration::from_millis(100));
            attempt(Some(Attempt::Connect))
        },
        &|delay| {
            waits.lock().unwrap().push(delay);
            clock.advance(delay);
        },
    )
    .unwrap_err();
    assert_eq!(remaining, expected);
    assert_eq!(waits.into_inner().unwrap(), [Duration::ZERO, BACKOFF]);
    assert!(
        matches!(error, UsernamePasswordError::Transport { source } if source.kind() == io::ErrorKind::TimedOut)
    );
}

#[test]
fn sleep_reaches_deadline() {
    let clock = RetryClock(Mutex::new(Instant::now()));
    let mut remaining = Vec::new();
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_static("1"));
    let error = retry_post(
        &clock,
        |_| None,
        Duration::from_secs(2),
        &mut |left| {
            remaining.push(left);
            Ok(UpstreamResponse {
                status: 429,
                headers: headers.clone(),
                body: Vec::new(),
            })
        },
        &|delay| {
            assert_eq!(delay, Duration::from_secs(1));
            clock.advance(Duration::from_secs(2));
        },
    )
    .unwrap_err();
    assert_eq!(remaining, [Duration::from_secs(2)]);
    assert!(
        matches!(error, UsernamePasswordError::Transport { source } if source.kind() == io::ErrorKind::TimedOut)
    );
}

async fn broken_reply(response_bytes: &[u8]) -> TransportError {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let client = base_builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let ((), response) = join(
        async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            assert_ne!(socket.read(&mut request).await.unwrap(), 0);
            socket.write_all(response_bytes).await.unwrap();
            socket.shutdown().await.unwrap();
        },
        client.post(url).send(),
    )
    .await;
    let mut received = response.unwrap();
    let failure = read_bounded(&mut received, 1024).await.unwrap_err();
    TransportError::reading(failure)
}

const TRUNCATED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\nsecret";
const BAD_CHUNK: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nX\r\nsecret";
const OVERFLOW: &[u8] =
    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10000000000000000\r\nsecret";
// gzip of {} with the low bit of the CRC flipped so only decompression fails.
const BAD_GZIP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 22\r\n\r\n\
    \x1f\x8b\x08\0\0\0\0\0\0\x03\xab\xae\x05\0\x42\xbf\xa6\xa3\x02\0\0\0";
// The stored DEFLATE block is complete so only the gzip trailer is missing.
const MISSING_TRAILER: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Encoding: gzip\r\n\
    Content-Type: application/json\r\nContent-Length: 40\r\n\r\n\
    \x1f\x8b\x08\0\0\0\0\0\0\x03\x01\x19\0\xe6\xff{\"error\":\"invalid_grant\"}";

fn check_framing_warning(capture: &Capture, warning: Option<&str>) {
    let events = capture.events();
    let Some(message) = warning else {
        assert!(events.is_empty());
        return;
    };
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, Level::WARN);
    assert_eq!(events[0].message, message);
    assert!(events[0].fields.is_empty());
}

#[rstest]
#[case::exhausted(3, &[0, 1600, 3200], TRUNCATED, Some("Incomplete download."))]
#[case::unchanged_history(2, &[0, 1600, 1600], TRUNCATED, Some("Incomplete download."))]
#[case::initial(0, &[0], TRUNCATED, Some("Incomplete download."))]
#[case::invalid_size(3, &[0, 1600, 3200], BAD_CHUNK, Some("Unable to stream download."))]
#[case::chunk_history(2, &[0, 1600, 1600], BAD_CHUNK, Some("Unable to stream download."))]
#[case::chunk_overflow(3, &[0, 1600, 3200], OVERFLOW, Some("Unable to stream download."))]
#[case::gzip_checksum(3, &[0, 1600, 3200, 6400], BAD_GZIP, None)]
#[case::gzip_missing_trailer(3, &[0, 1600, 3200, 6400], MISSING_TRAILER, None)]
#[tokio::test]
async fn incomplete_grant_budget(
    #[case] throttles: usize,
    #[case] expected: &[u128],
    #[case] response_bytes: &[u8],
    #[case] warning: Option<&str>,
) {
    let fixture = Fixture::new(Vec::new());
    let failure = io::Error::other(broken_reply(response_bytes).await);
    let mut replies = repeat_with(|| attempt(Some(Attempt::Throttled)))
        .take(throttles)
        .chain([Err(failure), attempt(None)]);
    let capture = Capture::default();
    let _guard = set_default(tracing_subscriber::registry().with(capture.clone()));
    let mut posts = 0_usize;
    let waits = Mutex::new(Vec::new());
    let result = retry_post(
        &*fixture.clock,
        |_| None,
        Duration::from_secs(30),
        &mut |_| {
            posts = posts.checked_add(1).unwrap();
            replies.next().unwrap()
        },
        &|delay| waits.lock().unwrap().push(delay.as_millis()),
    );
    assert_eq!(posts, expected.len().checked_add(1).unwrap());
    assert_eq!(waits.into_inner().unwrap(), expected);
    check_framing_warning(&capture, warning);
    if throttles < 3 || warning.is_none() {
        assert_eq!(result.unwrap().status, 200);
    } else {
        assert!(
            matches!(result, Err(UsernamePasswordError::Transport { source })
            if matches!(source.get_ref().and_then(|err| err.downcast_ref::<TransportError>()),
                Some(TransportError::Body(_))))
        );
    }
}

#[test]
fn whole_second_clock() {
    let fixture = Fixture::new(Vec::new());
    let before = Instant::now();
    let monotonic = fixture.clock.monotonic();
    assert!((before..=Instant::now()).contains(&monotonic));
    assert_eq!(fixture.clock.now_unix(), Duration::from_secs(1_700_000_000));
    fixture.clock.set(12);
    assert_eq!(fixture.clock.now_unix(), Duration::from_secs(12));
    fixture.clock.set(-1);
    assert_eq!(fixture.clock.now_unix(), Duration::ZERO);
}

#[rstest]
#[case::success_status(200, "")]
#[case::forbidden(403, "")]
#[case::no_uid(200, r#","client_info":"eyJ1dGlkIjoidCJ9""#)]
#[case::no_utid(200, r#","client_info":"eyJ1aWQiOiJ1In0""#)]
fn account_requires_subject(#[case] status: u16, #[case] extra: &str) {
    let payload = URL_SAFE_NO_PAD
        .encode(r#"{"aud":"client","exp":1700000900,"iss":"https://issuer/t","upn":"user"}"#);
    let body = format!(
        r#"{{"id_token":"header.{payload}.sig","access_token":"access","expires_in":900{extra}}}"#
    );
    let error = grant::grant(status, None, &body).unwrap_err();
    assert_eq!(error.to_string(), "Authentication failed: 'sub'");
    assert_eq!(error.wire_status(), Some(status));
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            sdk_status: None,
            source: PasswordTokenError::Account(RecordError::ClaimMissing { claim: "sub" }),
            ..
        }
    ));
}

#[rstest]
#[case::invalid_json("YmFk", true)]
#[case::bad_encoding("!!!!", false)]
fn account_failure_stops_oidc(#[case] client_info: &str, #[case] json: bool) {
    let payload = URL_SAFE_NO_PAD.encode(
        r#"{"aud":"client","exp":1,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let body = format!(
        r#"{{"id_token":"header.{payload}.sig","access_token":"access","expires_in":900,"client_info":"{client_info}"}}"#
    );
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let error = with_default(subscriber, || grant::grant(200, None, &body)).unwrap_err();
    let events = capture.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].message, "Azure ID token has expired");
    assert_eq!(
        error.to_string(),
        "Authentication failed: invalid client_info"
    );
    let UsernamePasswordError::Authentication {
        status: 200,
        sdk_status: None,
        source: PasswordTokenError::Account(source),
    } = error
    else {
        panic!("expected an account cache rejection");
    };
    if json {
        assert!(matches!(source, RecordError::ClientInfoJson(_)));
    } else {
        assert!(matches!(source, RecordError::ClientInfoBase64(_)));
    }
}

#[rstest]
#[case::account(
    r#"{"id_token_claims":{"aud":"client"}}"#,
    "Authentication failed: 'sub'"
)]
#[case::invalid_client(
    r#"{"client_info":"YmFk"}"#,
    "Authentication failed: invalid client_info"
)]
#[case::oauth(
    r#"{"error":"invalid_grant","id_token_claims":{"aud":"client"}}"#,
    "Authentication failed: invalid_grant"
)]
#[case::missing_access(
    r#"{"expires_in":"soon"}"#,
    "Authentication failed: the token response is missing access_token"
)]
fn account_before_missing_access(#[case] body: &str, #[case] message: &str) {
    let rejected = grant::grant(403, None, body).unwrap_err();
    assert_eq!(rejected.wire_status(), Some(403));
    assert_eq!(rejected.to_string(), message);
}
