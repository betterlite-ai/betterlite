use super::assert_identity;
use super::fixture::{
    CLIENT, Fixture, HOST, NOW, PASSWORD, Reply, USERNAME, input_for, openid, token,
};
use super::grant;
use super::scenarios::token_body;
use crate::azure_client_secret::ClientSecretError;
use crate::azure_username_password::token::{PasswordTokenError, request_token};
use crate::azure_username_password::{Throttle, UsernamePasswordError};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::error::Category;

fn realm_outcome(realm: Reply) -> (Result<(), String>, usize) {
    let fixture = Fixture::new(vec![openid(HOST), realm, token(&token_body())]);
    let outcome = fixture
        .provider(&input_for(USERNAME, PASSWORD, None))
        .unwrap()
        .token()
        .map(|_access| ())
        .map_err(|error| error.to_string());
    (outcome, fixture.transport.posts().len())
}

pub(super) fn managed_accounts_proceed() {
    for body in [
        r#"{"account_type":"Managed"}"#,
        "{}",
        r#"{"account_type":null}"#,
        r#"{"account_type":"federated"}"#,
    ] {
        assert_eq!(
            realm_outcome(Reply::ok("userrealm", body)),
            (Ok(()), 1),
            "{body}"
        );
    }
    assert_eq!(
        realm_outcome(Reply::status(404, "userrealm", "not found")),
        (Ok(()), 1)
    );
}

pub(super) fn federated_account_is_refused() {
    let (outcome, posts) = realm_outcome(Reply::ok(
        "userrealm",
        r#"{"account_type":"Federated","federation_protocol":"WSTrust"}"#,
    ));
    assert_eq!(
        outcome,
        Err(
            "Authentication failed: the account is federated, and the WS-Trust sign-in it needs is not supported"
                .to_owned()
        )
    );
    assert_eq!(posts, 0);
}

pub(super) fn realm_failures_stop_the_grant() {
    let cases = [
        (
            Reply::status(500, "userrealm", ""),
            "Authentication failed: HTTP Error: 500",
        ),
        (
            Reply::status(400, "userrealm", ""),
            "Authentication failed: HTTP Error: 400",
        ),
        (
            Reply::status(403, "userrealm", ""),
            "Authentication failed: HTTP Error: 403",
        ),
        (
            Reply::ok("userrealm", "<html>"),
            "the user realm response is not the expected JSON",
        ),
        (
            Reply::failure("userrealm"),
            "Authentication failed: connection reset",
        ),
    ];
    for (realm, message) in cases {
        assert_eq!(realm_outcome(realm), (Err(message.to_owned()), 0));
    }
}

#[rstest]
#[case::informational(199, 1, 4)]
#[case::managed(200, 86_399, 3)]
#[case::last_success(299, 1, 3)]
#[case::not_cached(300, 1, 4)]
#[case::elapsed(200, 86_400, 4)]
#[case::unsupported(404, 86_400, 3)]
#[case::redirect(302, 1, 4)]
fn realm_cache_lifetime(#[case] status: u16, #[case] seconds: i64, #[case] total: usize) {
    let fixture = Fixture::new(vec![
        Reply::status(status, "userrealm", "{}"),
        token(&token_body()),
        token(&token_body()),
    ]);
    let mut throttle = Throttle::default();
    let mut fetch = || {
        request_token(
            &*fixture.transport,
            &*fixture.clock,
            &grant::authority(),
            &input_for(USERNAME, PASSWORD, None),
            &mut throttle,
        )
    };
    fetch().unwrap();
    fixture.clock.set(NOW.checked_add(seconds).unwrap());
    fetch().unwrap();
    assert_eq!(fixture.transport.posts().len(), 2);
    assert_eq!(fixture.transport.requests().len(), total);
}

#[rstest]
#[case::empty_json(400, "application/json", "", true)]
#[case::plain(429, "text/plain", "slow down", true)]
#[case::text_parameters(429, "text/plain; charset=UTF-8", "slow down", true)]
#[case::broken_text_json(429, "text/json", "{", false)]
#[case::binary(429, "application/octet-stream", "data", false)]
#[case::malformed(400, "application/json", "{", false)]
fn cache_after_content_decoding(
    #[case] status: u16,
    #[case] media: &str,
    #[case] body: &str,
    #[case] cached: bool,
) {
    let fixture = Fixture::new(vec![
        Reply::status(status, "/token", body),
        token(&token_body()),
    ]);
    let endpoint = grant::Endpoint {
        transport: &fixture.transport,
        media: Some(media),
        retry_after: None,
    };
    let mut throttle = Throttle::default();
    let mut fetch = || {
        request_token(
            &endpoint,
            &*fixture.clock,
            &grant::authority(),
            &input_for(USERNAME, PASSWORD, None),
            &mut throttle,
        )
    };
    let first = fetch().unwrap_err();
    assert_eq!(first.wire_status(), Some(status));
    let second = fetch();
    if cached {
        assert_eq!(second.unwrap_err().to_string(), first.to_string());
        assert_eq!(fixture.transport.posts().len(), 1);
    } else {
        assert_eq!(fixture.transport.posts().len(), 2);
    }
    assert_eq!(
        fixture.transport.requests().len(),
        if cached { 2 } else { 3 }
    );
}

#[rstest]
#[case::throttled(429, None, true)]
#[case::server(500, None, true)]
#[case::bad_request(400, None, false)]
#[case::retry_after(400, Some("5"), true)]
fn password_change(#[case] status: u16, #[case] retry_after: Option<&str>, #[case] cached: bool) {
    let fixture = Fixture::new(vec![
        Reply::status(status, "/token", "{}"),
        token(&token_body()),
    ]);
    let mut throttle = Throttle::default();
    let endpoint = grant::Endpoint {
        transport: &fixture.transport,
        media: None,
        retry_after,
    };
    let mut fetch = |password| {
        request_token(
            &endpoint,
            &*fixture.clock,
            &grant::authority(),
            &input_for(USERNAME, password, None),
            &mut throttle,
        )
    };
    assert_eq!(fetch(PASSWORD).unwrap_err().wire_status(), Some(status));
    let next = fetch("updated");
    if cached {
        assert_eq!(next.unwrap_err().wire_status(), Some(status));
        assert_eq!(fixture.transport.posts().len(), 1);
    } else {
        assert_eq!(next.unwrap().access_token.expose_secret(), "tok-1");
        assert_eq!(fixture.transport.posts().len(), 2);
    }
}

#[rstest]
#[case::expires_in(r#""soon""#)]
#[case::expires_on(r#"900,"expires_on":"soon""#)]
#[case::ext_expires_in(r#"900,"ext_expires_in":"soon""#)]
fn invalid_lifetime_is_auth_failure(#[case] lifetime: &str) {
    let body = token_body().replace("3600", lifetime);
    let error = grant::grant(403, None, &body).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Authentication failed: invalid literal for int() with base 10: 'soon'"
    );
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::InvalidExpiry(..)
        }
    ));
}

#[rstest]
#[case::absolute_text(r#"900,"expires_on":"1700001800","ext_expires_in":2700"#)]
#[case::extended_text(r#"900,"expires_on":1700001800,"ext_expires_in":"2700""#)]
fn ancillary_expiry_keeps_lifetime(#[case] lifetime: &str) {
    let body = token_body().replace("3600", lifetime);
    let access = grant::grant(200, None, &body).unwrap();
    assert_eq!(access.expires_in, 900);
}

#[rstest]
#[case::absolute("expires_on", "false")]
#[case::extended("ext_expires_in", r#"{"message":"private"}"#)]
fn invalid_ancillary_expiry(#[case] field: &str, #[case] value: &str) {
    let body = token_body().replace("3600", &format!(r#"900,"{field}":{value}"#));
    let error = grant::grant(403, None, &body).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("private"));
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::FieldType { field: name }
        } if name == field
    ));
}

#[test]
fn nested_lifetime_is_shared_error() {
    let body = token_body().replace("3600", "{}");
    let error = grant::grant(403, None, &body).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Token(
            403,
            PasswordTokenError::Shared(ClientSecretError::TokenFieldType {
                field: "expires_in"
            })
        )
    ));
}

#[rstest]
#[case::no_content(204, "", Category::Eof, true)]
#[case::empty(200, "", Category::Eof, true)]
#[case::malformed(200, "{", Category::Eof, false)]
#[case::whitespace(200, " ", Category::Eof, false)]
#[case::wrong_shape(200, "null", Category::Data, true)]
#[case::trailing_data(200, "{}!", Category::Syntax, false)]
fn realm_decode_failure_cache(
    #[case] status: u16,
    #[case] body: &str,
    #[case] category: Category,
    #[case] cached: bool,
) {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(status, "userrealm", body),
        Reply::ok("userrealm", "{}"),
        token(&token_body()),
    ]);
    let provider = fixture
        .provider(&input_for(USERNAME, PASSWORD, None))
        .unwrap();
    let fetch = || {
        assert!(matches!(
            provider.token(),
            Err(UsernamePasswordError::Realm(source)) if source.classify() == category
        ));
    };
    fetch();
    if cached {
        fetch();
        fixture.clock.set(NOW + 86_399);
        fetch();
        fixture.clock.set(NOW + 86_400);
    }
    assert_eq!(fixture.transport.requests().len(), 2);
    assert!(fixture.transport.posts().is_empty());
    assert_eq!(provider.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.requests().len(), 4);
    assert_eq!(fixture.transport.posts().len(), 1);
}

#[test]
fn federated_discovery_is_cached() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::ok("userrealm", r#"{"account_type":"Federated"}"#),
        token(&token_body()),
    ]);
    let provider = fixture
        .provider(&input_for(USERNAME, PASSWORD, None))
        .unwrap();
    assert!(matches!(
        provider.token(),
        Err(UsernamePasswordError::FederatedAccount)
    ));
    assert!(matches!(
        provider.token(),
        Err(UsernamePasswordError::FederatedAccount)
    ));
    assert_eq!(fixture.transport.requests().len(), 2);
    fixture.clock.set(NOW + 86_400);
    assert_eq!(provider.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.requests().len(), 4);
}

#[rstest]
#[case::short_first(Some("10"), None, "last", "first")]
#[case::insertion_order(None, None, "last", "first")]
#[case::strict_capacity(None, Some("10"), "first", "last")]
fn throttle_evicts_earliest_expiry(
    #[case] first: Option<&str>,
    #[case] last: Option<&str>,
    #[case] retained: &str,
    #[case] evicted: &str,
) {
    let mut replies = vec![Reply::status(429, "/token", "{}"); 1024];
    replies.push(token(&token_body()));
    let fixture = Fixture::new(replies);
    let mut throttle = Throttle::default();
    let mut fetch = |scope: &str, retry_after| {
        request_token(
            &grant::Endpoint {
                transport: &fixture.transport,
                media: None,
                retry_after,
            },
            &*fixture.clock,
            &grant::authority(),
            &input_for(USERNAME, PASSWORD, Some(scope)),
            &mut throttle,
        )
    };
    assert_eq!(fetch("first", first).unwrap_err().wire_status(), Some(429));
    assert!(
        (1..1023_u16)
            .all(|index| fetch(&index.to_string(), None).unwrap_err().wire_status() == Some(429))
    );
    assert_eq!(fetch("first", None).unwrap_err().wire_status(), Some(429));
    assert_eq!(fixture.transport.posts().len(), 1023);
    assert_eq!(fetch("last", last).unwrap_err().wire_status(), Some(429));
    assert_eq!(fetch(retained, None).unwrap_err().wire_status(), Some(429));
    assert_eq!(fixture.transport.requests().len(), 1025);
    let grant = fetch(evicted, None).unwrap();
    assert_eq!(grant.access_token.expose_secret(), "tok-1");
    let posts = fixture.transport.posts();
    assert_eq!(posts.len(), 1025);
    assert_identity(posts.last().unwrap(), CLIENT, USERNAME, PASSWORD, evicted);
    assert_eq!(fixture.transport.requests().len(), 1026);
    assert_eq!(throttle.0.len(), 1024);
}

#[test]
fn grant_outlasts_realm() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::ok("userrealm", "{}"),
        Reply::status(403, "userrealm", "{}"),
        Reply::status(403, "/token", "{}"),
        Reply::status(429, "/token", "{}"),
    ]);
    let provider = fixture
        .provider(&input_for(USERNAME, PASSWORD, None))
        .unwrap();
    let status = || provider.token().unwrap_err().wire_status();
    assert_eq!(status(), Some(403));
    fixture.clock.set(NOW + 86_399);
    assert_eq!(status(), Some(429));
    fixture.clock.set(NOW + 86_400);
    assert_eq!(status(), Some(429));
    assert_eq!(fixture.transport.requests().len(), 4);
    fixture.clock.set(NOW + 86_459);
    assert_eq!(status(), Some(403));
    assert_eq!(fixture.transport.posts().len(), 2);
}

#[rstest]
#[case::shared_denial("scope", "changed", 429, 429)]
#[case::original_status("second", PASSWORD, 403, 400)]
fn cached_denial_status(
    #[case] scope: &str,
    #[case] password: &str,
    #[case] second: u16,
    #[case] replay: u16,
) {
    let fixture = Fixture::new(vec![
        Reply::status(400, "/token", r#"{"error":"invalid_grant"}"#),
        Reply::status(second, "/token", r#"{"error":"denied"}"#),
    ]);
    let mut throttle = Throttle::default();
    let mut fetch = |credentials| {
        request_token(
            &*fixture.transport,
            &*fixture.clock,
            &grant::authority(),
            credentials,
            &mut throttle,
        )
        .unwrap_err()
    };
    let original = input_for(USERNAME, PASSWORD, Some("scope"));
    let changed = input_for(USERNAME, password, Some(scope));
    assert_eq!(fetch(&original).wire_status(), Some(400));
    fixture.clock.set(NOW + 1);
    assert_eq!(fetch(&changed).wire_status(), Some(second));
    assert!(matches!(
        fetch(&original),
        UsernamePasswordError::Authentication {
            status,
            sdk_status: Some(attached),
            source: PasswordTokenError::OAuth { .. },
        } if status == replay && attached == replay
    ));
    assert_eq!(fixture.transport.posts().len(), 2);
}

#[test]
fn zero_delay_stores_only_discovery() {
    let fixture = Fixture::new(vec![Reply::status(429, "/token", "{}")]);
    let endpoint = grant::Endpoint {
        transport: &fixture.transport,
        media: None,
        retry_after: Some("0"),
    };
    let mut throttle = Throttle::default();
    let error = request_token(
        &endpoint,
        &*fixture.clock,
        &grant::authority(),
        &input_for(USERNAME, PASSWORD, None),
        &mut throttle,
    )
    .unwrap_err();
    assert_eq!(error.wire_status(), Some(429));
    assert_eq!(throttle.0.len(), 1);
}
