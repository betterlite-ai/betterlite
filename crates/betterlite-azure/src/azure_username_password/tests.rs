#![cfg(test)]

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretSlice, SecretString};

use crate::azure_client_secret::transport::HttpReply;
use crate::azure_username_password::UsernamePasswordError;
use crate::azure_username_password::provider::UsernamePasswordProvider;
use crate::azure_username_password::token::PasswordTokenError;
use crate::azure_username_password::transport::{GrantReply, HttpRequest, ReplyError, retry_delay};

use fixture::{
    CLIENT, Fixture, HOST, Reply, USERNAME, form_map, input, input_for, openid, scope_set, token,
};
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
            replayed += 1_usize;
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
    let media = name.strip_prefix("media_").unwrap();
    let header = str::from_utf8(bytes).unwrap();
    let reply = GrantReply {
        status: 403,
        content_type: Some(header.to_owned()),
        body: SecretSlice::from(br#"{"error":"invalid_grant"}"#.to_vec()),
    };
    let rejection = reply.decode(CLIENT, fixture::NOW).unwrap_err();
    if media.starts_with("json_") {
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
        assert!(matches!(cause, ReplyError::UnsupportedMediaType));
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
    Some(Duration::from_nanos(9_007_199_254_740_995))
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
    let result = retry_delay(429, &headers, fixture::NOW, BACKOFF, |_| None);
    if let Some(wait) = expected {
        assert_eq!(result.unwrap(), Some(wait));
    } else {
        let cause = rejection_cause(result.unwrap_err(), 429, None);
        assert!(matches!(cause, ReplyError::RetryAfter));
    }
}

#[rstest]
#[case::precise("9007199254740995e-6", Duration::from_nanos(9_007_199_254_740_995))]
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
    let delay = retry_delay(429, &headers, fixture::NOW, BACKOFF, |_| None).unwrap();
    assert_eq!(delay, Some(expected));
}
