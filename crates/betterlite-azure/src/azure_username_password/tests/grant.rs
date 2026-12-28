use std::io;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretSlice, SecretString};
use tracing::subscriber::with_default;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::azure_client_secret::authority::Authority;
use crate::azure_client_secret::transport::{HttpMethod, HttpReply};
use crate::azure_username_password::UsernamePasswordError;
use crate::azure_username_password::token::{PasswordToken, PasswordTokenError, request_token};
use crate::azure_username_password::transport::{GrantReply, HttpRequest, Transport};

use super::fixture::{
    Fixture, HOST, NOW, PASSWORD, USERNAME, input, input_for, openid, token, token_url,
};
use super::logs::Capture;
use super::scenarios::token_body;

struct Endpoint<'body> {
    status: u16,
    media: Option<&'body str>,
    body: &'body str,
}

impl Transport for Endpoint<'_> {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        assert_eq!(request.method, HttpMethod::Get);
        Ok(HttpReply {
            status: 404,
            body: SecretString::from(""),
        })
    }

    fn send_grant(&self, request: &HttpRequest) -> io::Result<GrantReply> {
        assert_eq!(request.method, HttpMethod::Post);
        Ok(GrantReply {
            status: self.status,
            content_type: self.media.map(str::to_owned),
            body: SecretSlice::from(self.body.as_bytes().to_vec()),
        })
    }
}

fn grant(
    status: u16,
    media: Option<&str>,
    body: &str,
) -> Result<PasswordToken, UsernamePasswordError> {
    let authority = Authority {
        instance: HOST.to_owned(),
        tenant: "organizations".to_owned(),
        token_endpoint: token_url(HOST),
    };
    request_token(
        &Endpoint {
            status,
            media,
            body,
        },
        &authority,
        &input_for(USERNAME, PASSWORD, None),
    )
}

#[test]
fn rejects_binary_grant() {
    let error = grant(200, Some("application/octet-stream"), &token_body()).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::UnsupportedMediaType,
        }
    ));
    assert!(!format!("{error} {error:?}").contains("tok-1"));
}

#[rstest]
#[case::text("text/plain", None)]
#[case::text_json("text/json", Some(403))]
#[case::vendor(" Application/Vnd.Ms+JSON ; charset=utf-8", Some(403))]
#[case::xml_fallback("application/xml", Some(403))]
#[case::empty("", Some(403))]
#[case::unrecognized_suffix("text/a_b+json", None)]
#[case::bare_suffix("text/+json", None)]
#[case::problem("text/az09+problem.v1-info+json", Some(403))]
fn oauth_response_status(#[case] media: &str, #[case] expected: Option<u16>) {
    let error = grant(403, Some(media), r#"{"error":"invalid_grant"}"#).unwrap_err();
    assert_eq!(error.to_string(), "Authentication failed: invalid_grant");
    let UsernamePasswordError::Authentication {
        status,
        sdk_status,
        source,
    } = error
    else {
        panic!("expected an authentication error");
    };
    assert_eq!(status, 403);
    assert_eq!(sdk_status, expected);
    assert!(matches!(source, PasswordTokenError::OAuth { .. }));
}

#[rstest]
#[case::below(399, r#"{"error":"invalid_grant"}"#, None)]
#[case::lower(400, r#"{"error":0}"#, Some(400))]
#[case::object(403, r#"{"error":{"code":"denied","message":"secret"}}"#, Some(403))]
#[case::null(403, r#"{"error":null}"#, Some(403))]
#[case::empty(403, r#"{"error":""}"#, Some(403))]
#[case::upper(499, r#"{"error":false,"error_description":"denied"}"#, Some(499))]
fn oauth_error_key(#[case] status: u16, #[case] body: &str, #[case] expected: Option<u16>) {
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
    assert!(matches!(source, PasswordTokenError::OAuth { .. }));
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
fn text_placeholder_matches() {
    let error = grant(401, Some("text/plain"), r#"{"error":"oauth_error"}"#).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 401,
            sdk_status: Some(401),
            source: PasswordTokenError::OAuth { .. },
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

#[test]
fn empty_binary_skips_media_check() {
    assert!(matches!(
        grant(401, Some("application/octet-stream"), ""),
        Err(UsernamePasswordError::Authentication {
            status: 401,
            sdk_status: None,
            source: PasswordTokenError::Json(_),
        })
    ));
}

#[test]
fn malformed_text_is_not_oauth() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(capture.clone());
    let error = with_default(subscriber, || grant(403, Some("text/plain"), "secret")).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::Json(_),
        }
    ));
    assert!(!format!("{error} {error:?}").contains("secret"));
    assert!(!format!("{:?}", capture.events()).contains("secret"));
}

#[test]
fn server_error_precedes_grant() {
    assert!(matches!(
        grant(500, Some("application/json"), &token_body()),
        Err(UsernamePasswordError::Authentication {
            status: 500,
            sdk_status: None,
            source: PasswordTokenError::Http(500),
        })
    ));
}

fn with_identity(claims: &str) -> String {
    let payload = URL_SAFE_NO_PAD.encode(claims);
    format!(
        r#"{{"id_token":"header.{payload}.sig","access_token":"access","expires_in":900,"id_token_claims":{{"aud":"ignored"}}}}"#
    )
}

#[test]
fn raw_identity_takes_precedence() {
    let body = with_identity(
        r#"{"aud":["other","client"],"exp":1,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
    let access = grant(499, Some("text/plain"), &body).unwrap();
    assert_eq!(access.access_token.expose_secret(), "access");
    assert_eq!(access.record.authority, "issuer");
    assert_eq!(access.record.tenant_id, "t");
    assert_eq!(access.record.home_account_id, "subject");
    assert_eq!(access.record.username, "user");
    assert_eq!(access.record.client_id, "client");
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
#[case::casing(r#""aud":"Client","exp":1"#)]
#[case::array(r#""aud":["other"],"exp":1"#)]
#[case::no_expiry(r#""aud":"client""#)]
#[case::bad_start(r#""aud":"client","exp":1,"nbf":"later""#)]
fn rejects_invalid_identity(#[case] fields: &str) {
    let body = with_identity(&format!(
        r#"{{{fields},"iss":"https://issuer/t","upn":"user","sub":"subject"}}"#
    ));
    let error = grant(200, None, &body).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("user"));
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
