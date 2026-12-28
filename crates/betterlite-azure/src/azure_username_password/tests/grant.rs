use std::io;
use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_http::proxy::UpstreamResponse;
use chrono::DateTime;
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretSlice};
use tracing::subscriber::with_default;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::azure_client_secret::ClientSecretError;
use crate::azure_client_secret::authority::Authority;
use crate::azure_client_secret::transport::{Clock, HttpMethod, HttpReply};
use crate::azure_default_chain::grant::{Grant as _, LinkError};
use crate::azure_default_chain::native::password::{EnvironmentPasswordGrant, State};
use crate::azure_username_password::provider::UsernamePasswordProvider;
use crate::azure_username_password::record::RecordError;
use crate::azure_username_password::token::{PasswordToken, PasswordTokenError, request_token};
use crate::azure_username_password::transport::{
    GRANT_BACKOFF_MS, GrantReply, HttpRequest, ReplyError, Transport, retry_delay, retry_post,
};
use crate::azure_username_password::{Throttle, UsernamePasswordError};

use super::fixture::{
    Fixture, FixtureClock, FixtureTransport, HOST, NOW, PASSWORD, Reply, TENANT, USERNAME, input,
    input_for, openid, token, token_url,
};
use super::logs::Capture;
use super::scenarios::token_body;

pub(super) struct Endpoint<'io> {
    pub(super) transport: &'io FixtureTransport,
    pub(super) media: Option<&'io str>,
    pub(super) retry_after: Option<&'io str>,
}

impl Transport for Endpoint<'_> {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        match request.method {
            HttpMethod::Get => self.transport.send(request),
            HttpMethod::Post => Err(io::Error::other("expected a realm GET")),
        }
    }

    fn send_grant(
        &self,
        post: &HttpRequest,
        clock: &dyn Clock,
    ) -> Result<GrantReply, UsernamePasswordError> {
        if post.method != HttpMethod::Post {
            return Err(UsernamePasswordError::from(io::Error::other(
                "expected a grant POST",
            )));
        }
        let mut reply = self.transport.send_grant(post, clock)?;
        reply.content_type = self.media.map(str::to_owned);
        reply.retry_after = self.retry_after.map(str::to_owned);
        Ok(reply)
    }
}

pub(super) fn authority() -> Authority {
    Authority {
        instance: HOST.to_owned(),
        tenant: "organizations".to_owned(),
        token_endpoint: token_url(HOST),
    }
}

pub(super) fn grant(
    status: u16,
    media: Option<&str>,
    body: &str,
) -> Result<PasswordToken, UsernamePasswordError> {
    let fixture = Fixture::new(vec![
        Reply::status(404, "/common/userrealm/", ""),
        Reply::status(status, "/oauth2/v2.0/token", body),
    ]);
    request_token(
        &Endpoint {
            transport: &fixture.transport,
            media,
            retry_after: None,
        },
        &*fixture.clock,
        &authority(),
        &input_for(USERNAME, PASSWORD, None),
        &mut Throttle::default(),
    )
}

#[rstest]
#[case::binary(200, Some("application/octet-stream"), &token_body())]
#[case::combined(200, Some("application/json, application/octet-stream"), &token_body())]
#[case::repeated(200, Some("application/json; version=1, application/octet-stream"), &token_body())]
#[case::conflict(200, Some("application/json; charset=utf-8; charset=utf-16"), &token_body())]
#[case::plain(403, Some("text/plain"), r#"{"error":"invalid_grant"}"#)]
#[case::xml(501, Some("application/xml"), "<error/>")]
#[case::xml_label(200, Some("application/xml"), &token_body())]
#[case::missing(403, None, "denied")]
#[case::empty(400, Some(""), "")]
#[case::malformed(200, Some("application/json"), "{")]
#[case::charset(200, Some("application/json; charset=utf-16"), &token_body())]
#[case::invalid_suffix(403, Some("text/a_b+json"), "{}")]
#[case::bare_suffix(403, Some("text/+json"), "{}")]
fn rejects_non_json_reply(#[case] status: u16, #[case] media: Option<&str>, #[case] body: &str) {
    let error = grant(status, media, body).unwrap_err();
    assert_eq!(error.wire_status(), Some(status));
    assert!(matches!(
        &error,
        UsernamePasswordError::Authentication {
            status: wire,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply { media_type, .. },
        } if *wire == status && media_type.as_deref() == media
    ));
    let message = error.to_string();
    assert!(message.contains(&format!("HTTP {status}")));
    assert!(
        message.contains(
            media
                .filter(|name| !name.is_empty())
                .unwrap_or("missing Content-Type")
        )
    );
    assert!(!format!("{error} {error:?}").contains("tok-1"));
}

#[rstest]
#[case::utf7("application/json; charset=UTF-7")]
#[case::ucs2("application/json; charset=UCS-2")]
#[case::cp424("text/plain; charset=cp424")]
#[case::cp037("text/plain; charset=cp037")]
#[case::legacy("application/json ; charset=cp037")]
fn unsupported_encoding(#[case] header: &str) {
    let body = token_body().replace("user@example.com", "user-\u{e9}@example.com");
    assert!(matches!(
        grant(200, Some(header), &body),
        Err(UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type: Some(media),
                source: ReplyError::UnsupportedMediaType,
            },
        }) if media == header
    ));
    let denial = r#"{"error":{"code":"denied","message":"secret"}}"#;
    let error = grant(403, Some(header), denial).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("secret"));
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type: Some(media),
                source: ReplyError::UnsupportedMediaType,
            },
        } if media == header
    ));
}

#[rstest]
#[case::missing(None)]
#[case::empty(Some(""))]
#[case::json(Some("application/json"))]
fn malformed_server_reply(#[case] media: Option<&str>) {
    let error = grant(501, media, "unexpected").unwrap_err();
    assert!(!format!("{error} {error:?}").contains("unexpected"));
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 501,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type,
                source: ReplyError::Json(_),
            },
        } if media_type.as_deref() == media
    ));
}

#[rstest]
#[case::json("application/json")]
#[case::text_json("text/json")]
#[case::vendor(" Application/Vnd.Ms+JSON ; charset=utf-8")]
#[case::empty("")]
#[case::problem("text/az09+problem.v1-info+json")]
fn oauth_response_status(#[case] media: &str) {
    let error = grant(403, Some(media), r#"{"error":"invalid_grant"}"#).unwrap_err();
    assert_eq!(error.to_string(), "Authentication failed: invalid_grant");
    assert_eq!(error.wire_status(), Some(403));
    let UsernamePasswordError::Authentication {
        status,
        sdk_status,
        source,
    } = error
    else {
        panic!("expected an authentication error");
    };
    assert_eq!(status, 403);
    assert_eq!(sdk_status, Some(403));
    assert!(matches!(source, PasswordTokenError::OAuth { .. }));
}

#[rstest]
#[case::below(399, r#"{"error":"invalid_grant"}"#, None, Some("invalid_grant"))]
#[case::lower(400, r#"{"error":0}"#, Some(400), None)]
#[case::object(
    403,
    r#"{"error":{"code":"denied","message":"secret"}}"#,
    Some(403),
    Some("denied")
)]
#[case::object_without_response(
    200,
    r#"{"error":{"code":"denied","message":"secret"}}"#,
    None,
    None
)]
#[case::nested(
    403,
    r#"{"error":{"code":{"value":"secret"},"message":"secret"}}"#,
    Some(403),
    None
)]
#[case::list(403, r#"{"error":["secret"]}"#, Some(403), None)]
#[case::service_lower(400, r#"{"error":{"code":"denied"}}"#, Some(400), Some("denied"))]
#[case::null(403, r#"{"error":null}"#, Some(403), None)]
#[case::empty(403, r#"{"error":""}"#, Some(403), Some(""))]
#[case::upper(
    499,
    r#"{"error":false,"error_description":"denied"}"#,
    Some(499),
    None
)]
fn oauth_error_key(
    #[case] status: u16,
    #[case] body: &str,
    #[case] expected: Option<u16>,
    #[case] service_code: Option<&str>,
) {
    let error = grant(status, None, body).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("secret"));
    let UsernamePasswordError::Authentication {
        status: wire,
        sdk_status,
        source,
    } = error
    else {
        panic!("expected an authentication error");
    };
    assert_eq!(wire, status);
    assert_eq!(sdk_status, expected);
    let PasswordTokenError::OAuth { code, .. } = source else {
        panic!("expected an OAuth error");
    };
    assert_eq!(code.as_deref(), service_code);
}

#[rstest]
#[case::json("application/json; charset=UTF-8")]
#[case::vendor(r#"application/vnd.ms+json; charset="utf-8""#)]
#[case::quoted(r#"application/json ; note="one, two; charset=utf-16"; Charset = "utf-8""#)]
fn utf8_json_grant(#[case] header: &str) {
    let body = format!("\u{feff}{}", token_body().replace("tok-1", "token-\u{e9}"));
    let token = grant(200, Some(header), &body).unwrap();
    assert_eq!(token.access_token.expose_secret(), "token-\u{e9}");
    let denial = format!("\u{feff}{}", r#"{"error":"invalid_grant"}"#);
    assert!(matches!(
        grant(403, Some(header), &denial),
        Err(UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: Some(403),
            source: PasswordTokenError::OAuth { code: Some(code), .. },
        }) if code == "invalid_grant"
    ));
}

#[test]
fn invalid_utf8_in_extra_field() {
    let reply = GrantReply {
        retry_after: None,
        status: 403,
        content_type: Some("application/json".to_owned()),
        body: SecretSlice::from(b"{\"error\":\"invalid_grant\",\"extra\":\"\xff\"}".to_vec()),
    };
    assert!(matches!(
        reply.decode("client", NOW),
        Err(UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type: Some(media),
                source: ReplyError::Utf8(_),
            },
        }) if media == "application/json"
    ));
}

#[test]
fn incomplete_grants_retain_status() {
    let bare = grant(403, None, r#"{"access_token":"access"}"#).unwrap_err();
    assert!(matches!(
        bare,
        UsernamePasswordError::Token(
            403,
            PasswordTokenError::Record(RecordError::IdentityTokenMissing)
        )
    ));
    let body = token_body().replace(r#""expires_in":3600,"#, "");
    let error = grant(401, None, &body).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Token(
            401,
            PasswordTokenError::Shared(ClientSecretError::TokenExpiresInMissing)
        )
    ));
}

#[test]
fn provider_rejection_wire_status() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(403, "/oauth2/v2.0/token", r#"{"access_token":"access"}"#),
    ]);
    let provider = fixture
        .provider(&input_for(USERNAME, PASSWORD, None))
        .unwrap();
    let error = provider.token().unwrap_err();
    assert_eq!(error.wire_status(), Some(403));
    assert!(matches!(
        error,
        UsernamePasswordError::Token(
            403,
            PasswordTokenError::Record(RecordError::IdentityTokenMissing)
        )
    ));
    assert_eq!(UsernamePasswordError::ReservedScope.wire_status(), None);
}

#[test]
fn forbidden_without_error() {
    assert!(matches!(
        grant(403, Some("application/json"), "{}"),
        Err(UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::AccessTokenMissing { .. }
        })
    ));
}

#[test]
fn invalid_raw_identity_precedes_oauth_failure() {
    let body = r#"{"error":"invalid_grant","id_token":"opaque"}"#;
    let error = grant(403, None, body).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::MissingPayload,
        }
    ));
}

#[test]
fn non_string_error_keeps_detail() {
    let body =
        r#"{"error":7,"error_description":"denied","client_info":false,"id_token_claims":42}"#;
    let error = grant(403, Some("application/json"), body).unwrap_err();
    assert_eq!(error.to_string(), "Authentication failed: denied");
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: Some(403),
            source: PasswordTokenError::OAuth { code: None, .. },
        }
    ));
}

#[test]
fn description_alone_has_no_code() {
    let body = r#"{"error_description":"reason"}"#;
    let error = grant(403, None, body).unwrap_err();
    assert_eq!(error.to_string(), "Authentication failed: reason");
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::AccessTokenMissing { .. },
        }
    ));
}

#[rstest]
#[case::text("text/plain")]
#[case::json("application/json")]
fn malformed_text_is_not_oauth(#[case] media: &str) {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let error = with_default(subscriber, || grant(403, Some(media), "secret")).unwrap_err();
    assert!(matches!(
        &error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type: Some(content_type),
                source: ReplyError::NonJson | ReplyError::Json(_),
            },
        } if content_type == media
    ));
    assert!(!format!("{error} {error:?}").contains("secret"));
    assert!(!format!("{:?}", capture.events()).contains("secret"));
}

#[rstest]
#[case::complete(500, &token_body())]
#[case::null(501, "null")]
#[case::array(501, "[]")]
fn server_error_precedes_grant(#[case] status: u16, #[case] body: &str) {
    assert!(matches!(
        grant(status, Some("application/json"), body),
        Err(UsernamePasswordError::Authentication {
            status: wire,
            sdk_status: None,
            source: PasswordTokenError::Http(http),
        }) if wire == status && http == status
    ));
}

fn with_identity(claims: &str) -> String {
    let payload = URL_SAFE_NO_PAD.encode(claims);
    format!(
        r#"{{"id_token":"header.{payload}.sig","access_token":"access","expires_in":900,"id_token_claims":{{"aud":"ignored","iss":"https://fallback/t","sub":"fallback","upn":"other"}}}}"#
    )
}

#[test]
fn raw_identity_takes_precedence() {
    let body = with_identity(
        r#"{"aud":["other","client"],"exp":1,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let access = grant(499, Some("application/json"), &body).unwrap();
    assert_eq!(access.access_token.expose_secret(), "access");
    assert_eq!(access.record.authority, "issuer");
    assert_eq!(access.record.tenant_id, "t");
    assert_eq!(access.record.home_account_id, "subject");
    assert_eq!(access.record.username, "user");
    assert_eq!(access.record.client_id, "client");
}

#[test]
fn supplied_account_needs_subject_before_raw_identity() {
    let valid = with_identity(
        r#"{"aud":"client","exp":1,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let body = valid.replace(
        r#","iss":"https://fallback/t","sub":"fallback","upn":"other""#,
        "",
    );
    let error = grant(200, None, &body).unwrap_err();
    assert_eq!(error.wire_status(), Some(200));
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::Account(RecordError::ClaimMissing { claim: "sub" })
        }
    ));
    let empty = body.replace(r#"{"aud":"ignored"}"#, "{}");
    assert_eq!(grant(200, None, &empty).unwrap().record.username, "user");
    let null = body.replace(r#"{"aud":"ignored"}"#, r#"{"sub":null}"#);
    assert_eq!(grant(200, None, &null).unwrap().record.username, "user");
}

#[rstest]
#[case::client_info(r#""client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9""#)]
#[case::error(r#""error":"invalid_grant""#)]
fn skips_supplied_subject_check(#[case] field: &str) {
    let valid = with_identity(
        r#"{"aud":"client","exp":1,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let body = valid.replace(r#""sub":"fallback""#, r#""tid":"ignored""#);
    let fields = body.strip_prefix('{').unwrap();
    let grant_body = format!("{{{field},{fields}");
    assert_eq!(
        grant(200, None, &grant_body).unwrap().record.username,
        "user"
    );
}

#[test]
fn raw_identity_without_claims() {
    let payload = URL_SAFE_NO_PAD.encode(
        r#"{"aud":"client","exp":1,"iss":"https://issuer/t","preferred_username":"alice"}"#,
    );
    let body = format!(
        r#"{{"id_token":"header.{payload}.sig","access_token":"access","expires_in":"900","client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9"}}"#
    );
    let access = grant(200, Some("application/json"), &body).unwrap();
    assert_eq!(access.record.home_account_id, "uid.utid");
    assert_eq!(access.record.username, "alice");
    assert_eq!(access.expires_in, 900);
}

#[test]
fn empty_client_skips_audience() {
    let body = with_identity(
        r#"{"aud":"issuer-client","exp":1700001000,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let fixture = Fixture::new(vec![openid(HOST), token(&body)]);
    let provider = fixture
        .provider(&input("", USERNAME, PASSWORD, None))
        .unwrap();
    assert_eq!(provider.token().unwrap().record.client_id, "issuer-client");
}

#[rstest]
#[case::no_payload(r#""opaque""#)]
#[case::bad_base64(r#""header.!!!!.sig""#)]
#[case::non_string("false")]
#[case::null("null")]
fn invalid_raw_overrides_claims(#[case] raw: &str) {
    let original = token_body();
    let fields = original.strip_prefix('{').unwrap();
    let body = format!(r#"{{"id_token":{raw},{fields}"#);
    assert!(matches!(
        grant(200, None, &body),
        Err(UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            ..
        })
    ));
}

#[rstest]
#[case::casing(r#""aud":"Client","exp":1"#, true)]
#[case::array(r#""aud":["other"],"exp":1"#, true)]
#[case::no_expiry(r#""aud":"client""#, false)]
#[case::bad_start(r#""aud":"client","exp":1,"nbf":"later""#, false)]
#[case::quoted_expiry(r#""aud":"client","exp":"1700000000""#, false)]
fn rejects_invalid_identity(#[case] fields: &str, #[case] audience: bool) {
    let body = with_identity(&format!(
        r#"{{{fields},"iss":"https://issuer/t","upn":"user","sub":"subject"}}"#
    ));
    let error = grant(200, None, &body).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("user"));
    let UsernamePasswordError::Authentication {
        status: 200,
        sdk_status: None,
        source,
    } = error
    else {
        panic!("expected a rejected grant");
    };
    if audience {
        assert!(matches!(source, PasswordTokenError::Audience));
    } else {
        assert!(matches!(source, PasswordTokenError::Shape(_)));
    }
}

#[rstest]
#[case::boundary(NOW - 120, NOW + 120, 0)]
#[case::expired(NOW - 121, NOW, 1)]
#[case::early(NOW, NOW + 121, 1)]
fn clock_skew_warns(#[case] exp: i64, #[case] nbf: i64, #[case] warnings: usize) {
    let body = with_identity(&format!(
        r#"{{"aud":"client","exp":{exp},"nbf":{nbf},"iss":"https://issuer/t","upn":"private","sub":"subject"}}"#
    ));
    let fixture = Fixture::new(vec![openid(HOST), token(&body)]);
    let provider = fixture
        .provider(&input_for(USERNAME, PASSWORD, None))
        .unwrap();
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let access = with_default(subscriber, || provider.token()).unwrap();
    assert_eq!(access.expires_on, NOW + 900);
    let events = capture.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.level == tracing::Level::WARN)
            .count(),
        warnings
    );
    assert!(!format!("{events:?}").contains("private"));
}

#[rstest]
#[case::boundary(NOW, false)]
#[case::expired(NOW + 1, true)]
fn direct_clock_warns_for_expired_identity(#[case] now: i64, #[case] expired: bool) {
    let body = with_identity(
        r#"{"aud":"client","exp":1699999880,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let fixture = Fixture::new(vec![token(&body)]);
    fixture.clock.set(now);
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let credentials = input_for(USERNAME, PASSWORD, None);
    let mut throttle = Throttle::default();
    let mut fetch = || {
        request_token(
            &*fixture.transport,
            &*fixture.clock,
            &authority(),
            &credentials,
            &mut throttle,
        )
    };
    let access = with_default(subscriber, &mut fetch).unwrap();
    assert!(matches!(
        fetch(),
        Err(UsernamePasswordError::Transport { .. })
    ));
    assert_eq!(fixture.transport.posts().len(), 2);
    assert_eq!(access.expires_in, 900);
    let events = capture.events();
    assert_eq!(
        events
            .iter()
            .any(|event| event.message == "Azure ID token has expired"),
        expired
    );
}

struct RetriedPost {
    transport: Arc<FixtureTransport>,
    clock: Arc<FixtureClock>,
}

impl Transport for RetriedPost {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        self.transport.send(request)
    }

    fn send_grant(
        &self,
        post: &HttpRequest,
        clock: &dyn Clock,
    ) -> Result<GrantReply, UsernamePasswordError> {
        let first = self.send(post)?;
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("2"));
        let delay = retry_delay(
            first.status,
            &headers,
            clock.now_unix(),
            Duration::ZERO,
            |_| None,
        )?;
        if delay != Some(Duration::from_secs(2)) || clock.now_unix_seconds() != NOW {
            return Err(UsernamePasswordError::from(io::Error::other(
                "expected retry using provider clock",
            )));
        }
        self.clock.set(NOW + 2);
        let reply = self.send(post)?;
        Ok(GrantReply {
            retry_after: None,
            status: reply.status,
            content_type: None,
            body: SecretSlice::from(reply.body.expose_secret().as_bytes().to_vec()),
        })
    }
}

fn delayed_grant() -> (Fixture, RetriedPost) {
    let body = with_identity(
        r#"{"aud":"client","exp":1699999881,"nbf":1700000121,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    ).replace(r#""expires_in":900"#, r#""expires_in":900,"refresh_in":120,"refresh_on":1"#);
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(429, "/oauth2/v2.0/token", "{}"),
        token(&body),
    ]);
    let transport = RetriedPost {
        transport: Arc::clone(&fixture.transport),
        clock: Arc::clone(&fixture.clock),
    };
    (fixture, transport)
}

fn assert_expired_only(capture: &Capture) {
    let events = capture.events();
    let warnings: Vec<_> = events
        .iter()
        .filter(|event| event.level == tracing::Level::WARN)
        .map(|event| event.message.as_str())
        .collect();
    assert_eq!(warnings, ["Azure ID token has expired"]);
}

#[test]
fn environment_retry_uses_credential_clock() {
    let (fixture, transport) = delayed_grant();
    let credential = EnvironmentPasswordGrant {
        input: input_for(USERNAME, PASSWORD, None),
        tenant: TENANT.to_owned(),
        authority_host: HOST.to_owned(),
        transport: &transport,
        clock: fixture.clock,
        state: Mutex::new(State::default()),
    };
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let access = with_default(subscriber, || credential.token()).unwrap();
    assert_eq!(access.expires_on, Some(NOW + 900));
    assert_eq!(access.refresh_on, Some(NOW + 122));
    assert_eq!(access.token.expose_secret(), "access");
    assert_eq!(fixture.transport.posts().len(), 2);
    assert_expired_only(&capture);
}

#[rstest]
#[case::provider(false)]
#[case::direct(true)]
fn retry_crosses_skew_boundary(#[case] direct: bool) {
    let (fixture, transport) = delayed_grant();
    let credentials = input_for(USERNAME, PASSWORD, None);
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    if direct {
        let result = with_default(subscriber, || {
            request_token(
                &transport,
                &*fixture.clock,
                &authority(),
                &credentials,
                &mut Throttle::default(),
            )
        });
        let response = result.unwrap();
        assert_eq!(response.expires_in, 900);
        assert_eq!(response.refresh_on, Some(NOW + 122));
    } else {
        let provider =
            UsernamePasswordProvider::new(&credentials, None, Arc::new(transport), fixture.clock)
                .unwrap();
        let access = with_default(subscriber, || provider.token()).unwrap();
        assert_eq!(access.expires_on, NOW + 900);
        assert_eq!(access.refresh_on, Some(NOW + 122));
    }
    assert_eq!(fixture.transport.posts().len(), 2);
    assert_expired_only(&capture);
}

#[rstest]
#[case::matching("client", true)]
#[case::mismatch("other", false)]
fn missing_exp_after_start_warning(#[case] aud: &str, #[case] matching: bool) {
    let body = with_identity(&format!(r#"{{"aud":"{aud}","nbf":1700000121}}"#));
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let error = with_default(subscriber, || grant(200, None, &body)).unwrap_err();
    let UsernamePasswordError::Authentication { source, .. } = error else {
        panic!("expected an identity rejection");
    };
    if matching {
        assert!(matches!(source, PasswordTokenError::Shape(_)));
    } else {
        assert!(matches!(source, PasswordTokenError::Audience));
    }
    let events = capture.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, tracing::Level::WARN);
    assert_eq!(events[0].message, "Azure ID token is not yet valid");
}

#[rstest]
#[case::absent("", 2)]
#[case::empty(r#","id_token_claims":{}"#, 2)]
#[case::supplied(r#","id_token_claims":{"sub":"broker"}"#, 1)]
#[case::client_info(r#","client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9""#, 2)]
#[case::oauth(r#","error":"invalid_grant""#, 1)]
fn identity_warning_stages(#[case] extra: &str, #[case] expected: usize) {
    let payload = URL_SAFE_NO_PAD.encode(
        r#"{"aud":"client","exp":1,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let body = format!(
        r#"{{"id_token":"header.{payload}.sig","access_token":"access","expires_in":900{extra}}}"#
    );
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let access = with_default(subscriber, || grant(200, None, &body)).unwrap();
    assert_eq!(access.record.username, "user");
    let events = capture.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.message == "Azure ID token has expired")
            .count(),
        expected
    );
}

#[test]
fn refresh_preserves_absolute_time() {
    let body = token_body().replace(
        r#""expires_in":3600"#,
        r#""expires_in":3600,"refresh_on":1700000200"#,
    );
    assert_eq!(grant(200, None, &body).unwrap().refresh_on, Some(NOW + 200));
}

#[rstest]
#[case::explicit(Some(".5"), [0, 500, 2100, 5300])]
#[case::exponential(None, [0, 0, 1600, 4800])]
fn grant_post_schedule(#[case] delay: Option<&'static str>, #[case] expected: [u64; 4]) {
    let fixture = Fixture::new(Vec::new());
    let elapsed = Mutex::new(Duration::ZERO);
    let mut sent = Vec::new();
    let mut headers = HeaderMap::new();
    if let Some(raw) = delay {
        headers.insert("retry-after", HeaderValue::from_static(raw));
    }
    let reply = retry_post(
        &*fixture.clock,
        |_| None,
        Duration::from_secs(30),
        &mut |_remaining| {
            sent.push(*elapsed.lock().unwrap());
            Ok(UpstreamResponse {
                headers: mem::take(&mut headers),
                status: if sent.len() == 4 { 200 } else { 429 },
                body: token_body().into_bytes(),
            })
        },
        &|wait| {
            let mut current = elapsed.lock().unwrap();
            *current = current.checked_add(wait).unwrap();
        },
    )
    .unwrap();
    assert_eq!(sent, expected.map(Duration::from_millis));
    assert_eq!(reply.status, 200);
    assert_eq!(reply.decode("client", NOW).unwrap().expires_in, 3600);
}

#[rstest]
#[case::inside("client", "1699999880.5", "1700000119.5", &[])]
#[case::expired("client", "1699999879.5", "1700000120", &["Azure ID token has expired"])]
#[case::early("client", "1700000000.5", "1700000120.5", &["Azure ID token is not yet valid"])]
#[case::order("other", "1699999879.5", "1700000120.5", &["Azure ID token is not yet valid"])]
fn shared_time_warnings(
    #[case] aud: &str,
    #[case] exp: &str,
    #[case] nbf: &str,
    #[case] expected: &[&str],
) {
    let body = with_identity(&format!(
        r#"{{"aud":"{aud}","exp":{exp},"nbf":{nbf},"iss":"https://issuer/t","upn":"private","sub":"subject"}}"#
    ));
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let result = with_default(subscriber, || grant(200, None, &body));
    if aud == "client" {
        assert_eq!(result.unwrap().expires_in, 900);
    } else {
        assert!(matches!(
            result,
            Err(UsernamePasswordError::Authentication {
                source: PasswordTokenError::Audience,
                ..
            })
        ));
    }
    let events = capture.events();
    let warnings: Vec<_> = events
        .iter()
        .filter(|event| event.level == tracing::Level::WARN)
        .map(|event| event.message.as_str())
        .collect();
    assert_eq!(warnings, expected);
}

#[rstest]
#[case::below(399, "retry-after", "5", None)]
#[case::seconds(429, "retry-after", "5", Some(5000))]
#[case::fraction(429, "retry-after", "1.5", Some(1500))]
#[case::explicit(400, "retry-after", "1.25", Some(1250))]
#[case::date(400, "retry-after", "Tue, 14 Nov 2023 22:13:23 GMT", Some(3000))]
#[case::last_second(429, "retry-after", "Sat, 31 Dec 2016 23:59:59 GMT", Some(1600))]
#[case::past(429, "retry-after", "Tue, 14 Nov 2023 22:13:19 GMT", Some(1600))]
#[case::ms_date(429, "retry-after-ms", "Tue, 14 Nov 2023 22:13:23 GMT", Some(3))]
#[case::empty(400, "retry-after", "", None)]
#[case::before(407, "retry-after-ms", "1", None)]
#[case::timeout(408, "retry-after-ms", "20", Some(20))]
#[case::throttled(429, "x-ms-retry-after-ms", "25", Some(25))]
#[case::unimplemented(501, "unused", "1", None)]
#[case::gateway(502, "retry-after", "0", Some(1600))]
#[case::unsupported_version(505, "unused", "", None)]
#[case::variant(506, "unused", "", Some(1600))]
#[case::upper(998, "unused", "", Some(1600))]
#[case::beyond(999, "unused", "", None)]
#[case::leading_point(429, "retry-after", ".5", Some(500))]
#[case::exponent(429, "retry-after", "1e-1", Some(100))]
#[case::signed(429, "retry-after", "+.1_5E+0_1", Some(1500))]
#[case::tiny(429, "retry-after", "1e-29", Some(0))]
#[case::negative(429, "retry-after", "-2", Some(1600))]
#[case::negative_exponent(429, "retry-after-ms", "1_0e-1", Some(1))]
#[case::nan(429, "retry-after", "NaN", Some(1600))]
fn grant_retry_policy(
    #[case] status: u16,
    #[case] name: &'static str,
    #[case] value: &str,
    #[case] delay: Option<u64>,
) {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_str(value).unwrap());
    assert_eq!(
        GRANT_BACKOFF_MS,
        [
            0_u64, 1600, 3200, 6400, 12_800, 25_600, 51_200, 102_400, 120_000
        ]
    );
    assert_eq!(
        retry_delay(
            status,
            &headers,
            Duration::from_secs(NOW.unsigned_abs()),
            Duration::from_millis(GRANT_BACKOFF_MS[1]),
            |text| DateTime::parse_from_rfc2822(text)
                .ok()
                .map(|dt| dt.timestamp())
        )
        .unwrap(),
        delay.map(Duration::from_millis)
    );
}

#[rstest]
#[case::seconds(Some("2"), Some("50"), 2000)]
#[case::milliseconds(None, Some("50"), 50)]
#[case::azure(None, None, 75)]
#[case::empty_seconds(Some(""), Some("50"), 50)]
#[case::empty_milliseconds(None, Some(""), 75)]
fn retry_header_precedence(
    #[case] seconds: Option<&'static str>,
    #[case] milliseconds: Option<&'static str>,
    #[case] expected: u64,
) {
    let mut headers = HeaderMap::new();
    if let Some(value) = seconds {
        headers.insert("retry-after", HeaderValue::from_static(value));
    }
    if let Some(value) = milliseconds {
        headers.insert("retry-after-ms", HeaderValue::from_static(value));
    }
    headers.insert("x-ms-retry-after-ms", HeaderValue::from_static("75"));
    let delay = retry_delay(429, &headers, Duration::ZERO, Duration::ZERO, |_| None).unwrap();
    assert_eq!(delay, Some(Duration::from_millis(expected)));
}

#[test]
fn environment_throttle_reuses_terminal_reply() {
    let fixture = Fixture::new(vec![
        openid(HOST),
        Reply::status(429, "/oauth2/v2.0/token", r#"{"error":"slow_down"}"#),
        token(&token_body()),
    ]);
    let clock = Arc::clone(&fixture.clock);
    let credential = EnvironmentPasswordGrant {
        input: input_for(USERNAME, PASSWORD, None),
        tenant: TENANT.to_owned(),
        authority_host: HOST.to_owned(),
        transport: &*fixture.transport,
        clock,
        state: Mutex::new(State::default()),
    };
    let LinkError::Authentication(first) = credential.token().unwrap_err() else {
        panic!("expected a terminal grant rejection");
    };
    assert!(first.contains("slow_down"));
    fixture.clock.set(NOW + 59);
    assert!(
        matches!(credential.token(), Err(LinkError::Authentication(message)) if message == first)
    );
    assert_eq!(fixture.transport.posts().len(), 1);
    fixture.clock.set(NOW + 60);
    assert_eq!(credential.token().unwrap().token.expose_secret(), "tok-1");
    assert_eq!(fixture.transport.posts().len(), 2);
}
