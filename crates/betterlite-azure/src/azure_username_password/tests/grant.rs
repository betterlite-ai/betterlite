use std::error::Error as _;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http::{HeaderMap, HeaderValue};
use rs_charset::ConvError;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretSlice};
use tracing::subscriber::with_default;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::azure_client_secret::ClientSecretError;
use crate::azure_client_secret::authority::Authority;
use crate::azure_client_secret::transport::{Clock, HttpMethod, HttpReply};
use crate::azure_default_chain::grant::Grant as _;
use crate::azure_default_chain::native::password::{EnvironmentPasswordGrant, State};
use crate::azure_username_password::UsernamePasswordError;
use crate::azure_username_password::provider::UsernamePasswordProvider;
use crate::azure_username_password::record::RecordError;
use crate::azure_username_password::token::{PasswordToken, PasswordTokenError, request_token};
use crate::azure_username_password::transport::{
    GRANT_BACKOFF_MS, GrantReply, HttpRequest, Transport, retry_delay,
};

use super::fixture::{
    Fixture, FixtureClock, FixtureTransport, HOST, NOW, PASSWORD, Reply, TENANT, USERNAME, input,
    input_for, openid, token, token_url,
};
use super::logs::Capture;
use super::scenarios::token_body;

struct Endpoint<'io> {
    transport: &'io FixtureTransport,
    media: Option<&'io str>,
}

impl Transport for Endpoint<'_> {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        match request.method {
            HttpMethod::Get => self.transport.send(request),
            HttpMethod::Post => Err(io::Error::other("expected a realm GET")),
        }
    }

    fn send_grant(&self, request: &HttpRequest, clock: &dyn Clock) -> io::Result<GrantReply> {
        if request.method != HttpMethod::Post {
            return Err(io::Error::other("expected a grant POST"));
        }
        let mut reply = self.transport.send_grant(request, clock)?;
        reply.content_type = self.media.map(str::to_owned);
        Ok(reply)
    }
}

fn authority() -> Authority {
    Authority {
        instance: HOST.to_owned(),
        tenant: "organizations".to_owned(),
        token_endpoint: token_url(HOST),
    }
}

fn grant(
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
        },
        &*fixture.clock,
        &authority(),
        &input_for(USERNAME, PASSWORD, None),
    )
}

#[rstest]
#[case::binary("application/octet-stream")]
#[case::combined("application/json, application/octet-stream")]
fn rejects_binary_grant(#[case] media: &str) {
    let error = grant(200, Some(media), &token_body()).unwrap_err();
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
#[case::text_charset("text/plain; charset=utf-8", None)]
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
    assert_eq!(sdk_status, expected);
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
#[case::default("application/json")]
#[case::lower("application/json; charset=utf-8")]
#[case::signature("application/json; charset=UTF-8-SIG")]
#[case::unknown("application/json; charset=unknown")]
fn bom_grant_and_error(#[case] header: &str) {
    let body = format!("\u{feff}{}", token_body());
    let token = grant(200, Some(header), &body).unwrap();
    assert_eq!(token.access_token.expose_secret(), "tok-1");
    let denial = format!("\u{feff}{}", r#"{"error":"invalid_grant"}"#);
    let error = grant(403, Some(header), &denial).unwrap_err();
    assert!(matches!(error, UsernamePasswordError::Authentication {
        status: 403, sdk_status: Some(403), source: PasswordTokenError::OAuth { code: Some(code), .. }
    } if code == "invalid_grant"));
}

#[rstest]
#[case::uppercase("application/json; charset=UTF-8")]
#[case::alias("application/json; charset=utf8")]
#[case::quoted(r#"application/json ; Charset = "UTF-8""#)]
#[case::short("application/json; charset=u8")]
#[case::page("application/json; charset=cp65001")]
fn bom_kept_by_utf8_alias(#[case] header: &str) {
    let body = format!("\u{feff}{}", token_body());
    assert!(matches!(
        grant(200, Some(header), &body),
        Err(UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::Json(_)
        })
    ));
    let denial = format!("\u{feff}{}", r#"{"error":"invalid_grant"}"#);
    assert!(matches!(
        grant(403, Some(header), &denial),
        Err(UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::Json(_)
        })
    ));
}

#[rstest]
#[case::space("application/json ; charset=utf-32")]
#[case::tab("application/json\t; charset = utf-32")]
#[case::quoted(r#"application/json; note="test; charset=utf-8"; CHARSET="utf-32""#)]
#[case::escaped(r#"application/json; note="\"; charset=utf-8; test"; charset=u32"#)]
#[case::escaped_slash(r#"application/json; note="\\"; charset=utf-32"#)]
#[case::quoted_semicolon(
    r#"application/json; note="test; charset=utf-8; ignored"; charset=utf-32"#
)]
#[case::first("application/json; charset=utf-32; charset=utf-8")]
#[case::ebcdic("application/json; charset=cp037")]
#[case::ibm("application/json; charset=IBM037")]
fn wide_grant_charset(#[case] header: &str) {
    assert!(matches!(
        grant(200, Some(header), &token_body()),
        Err(UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::Charset
        })
    ));
    assert!(matches!(
        grant(403, Some(header), r#"{"error":"invalid_grant"}"#),
        Err(UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::Charset
        })
    ));
}

#[rstest]
#[case::unquoted("application/json; charset=utf-16", &token_body())]
#[case::wide("application/json; charset=utf-32", &token_body())]
#[case::wide_be("application/json; charset=UTF-32BE", &token_body())]
#[case::ascii("application/json; charset=us-ascii", &token_body().replace("tok-1", "token-\u{e9}"))]
#[case::ansi("application/json; charset=ANSI_X3.4-1968", &token_body().replace("tok-1", "token-\u{e9}"))]
#[case::numeric("application/json; charset=646", &token_body().replace("tok-1", "token-\u{e9}"))]
#[case::ascii_mark("application/json; charset=ascii", &format!("\u{feff}{}", token_body()))]
#[case::latin_mark("application/json; charset=iso-8859-1", &format!("\u{feff}{}", token_body()))]
#[case::even("application/json; charset=utf-16", "{}")]
#[case::short("application/json; charset=u16", "{}")]
#[case::odd_text("text/plain; charset=utf-16", "{} ")]
#[case::quoted(
    r#"application/json; version=2; Charset="UTF-16""#,
    r#"{"error":"invalid_grant"}"#
)]
fn mismatched_charset(#[case] header: &str, #[case] body: &str) {
    let error = grant(403, Some(header), body).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::Charset | PasswordTokenError::Json(_)
        }
    ));
}

#[rstest]
#[case::latin("application/json; charset=iso-8859-1")]
#[case::oem("application/json; charset=cp437")]
#[case::utf8("application/json; charset=UTF-8")]
#[case::alias("application/json; charset=utf8")]
#[case::unknown("application/json; charset=unknown")]
#[case::latin_alias("application/json; charset=latin")]
#[case::windows("application/json; charset=1252")]
#[case::unregistered("application/json; charset=CP-437")]
fn msal_reads_utf8(#[case] header: &str) {
    let expected = "token-\u{e9}";
    let body = token_body().replace("tok-1", expected);
    let token = grant(200, Some(header), &body).unwrap();
    assert_eq!(token.access_token.expose_secret(), expected);
}

#[rstest]
#[case::nested(
    "{\"error\":{\"code\":\"denied\",\"message\":\"secret-\u{e9}\"}}",
    None,
    None
)]
#[case::array(
    "{\"error\":{\"code\":\"denied\",\"details\":[\"secret-\u{e9}\"]}}",
    None,
    None
)]
#[case::outside(
    "{\"error\":{\"code\":\"denied\"},\"detail\":\"secret-\u{e9}\"}",
    Some(403),
    Some("denied")
)]
#[case::escaped(
    r#"{"error":{"code":"denied","message":"secret-\u00e9"}}"#,
    Some(403),
    Some("denied")
)]
fn charset_error_match(
    #[case] body: &str,
    #[case] expected: Option<u16>,
    #[case] service: Option<&str>,
    #[values("iso-8859-1", "cp437", "IBM437", "cp850", "latin", "1252")] charset: &str,
) {
    let header = format!("application/json; charset={charset}");
    let error = grant(403, Some(&header), body).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("secret-\u{e9}"));
    let UsernamePasswordError::Authentication {
        status: 403,
        sdk_status,
        source: PasswordTokenError::OAuth { code, .. },
    } = error
    else {
        panic!("expected an OAuth rejection");
    };
    assert_eq!(sdk_status, expected);
    assert_eq!(code.as_deref(), service);
}

#[rstest]
#[case::us("us-ascii")]
#[case::ansi("ANSI_X3.4-1968")]
#[case::iso("iso-ir-6")]
#[case::alternative("ansi-x3-4-1968")]
fn ascii_grant_accepts_ascii(#[case] label: &str) {
    let header = format!("application/json; charset={label}");
    let token = grant(200, Some(&header), &token_body()).unwrap();
    assert_eq!(token.access_token.expose_secret(), "tok-1");
    let non_ascii = token_body().replace("tok-1", "token-\u{e9}");
    assert!(matches!(
        grant(200, Some(&header), &non_ascii),
        Err(UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::Charset
        })
    ));
}

#[test]
fn unknown_legacy_alias_uses_utf8() {
    let header = "application/json; charset=CP-437";
    let denial = "{\"error\":{\"code\":\"denied\",\"message\":\"secret-\u{e9}\"}}";
    assert!(matches!(
        grant(403, Some(header), denial),
        Err(UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: Some(403),
            source: PasswordTokenError::OAuth { code: Some(code), .. }
        }) if code == "denied"
    ));
}

#[rstest]
#[case::little("UTF-16LE")]
#[case::big("UTF-16BE")]
fn truncated_text_unit(#[case] charset: &str) {
    let header = format!("text/plain; charset={charset}");
    let odd = token_body();
    assert!(!odd.len().is_multiple_of(2));
    assert!(matches!(
        grant(200, Some(&header), &odd),
        Err(UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::Charset
        })
    ));
    let even = format!("{odd} ");
    let token = grant(200, Some(&header), &even).unwrap();
    assert_eq!(token.access_token.expose_secret(), "tok-1");
}

#[test]
fn conversion_failure_keeps_source() {
    let error = PasswordTokenError::from(ConvError::OutOfMemory);
    assert_eq!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<ConvError>()),
        Some(&ConvError::OutOfMemory)
    );
}

#[test]
fn invalid_utf8_in_extra_field() {
    let reply = GrantReply {
        status: 403,
        content_type: Some("application/json".to_owned()),
        body: SecretSlice::from(b"{\"error\":\"invalid_grant\",\"extra\":\"\xff\"}".to_vec()),
    };
    assert!(matches!(
        reply.decode("client", NOW),
        Err(UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::Utf8(_)
        })
    ));
}

#[test]
fn incomplete_grants_retain_status() {
    let bare = grant(403, None, r#"{"access_token":"access"}"#).unwrap_err();
    assert!(matches!(
        bare,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::Record(RecordError::IdentityTokenMissing)
        }
    ));
    let body = token_body().replace(r#""expires_in":3600,"#, "");
    let error = grant(401, None, &body).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 401,
            sdk_status: None,
            source: PasswordTokenError::Shared(ClientSecretError::TokenExpiresInMissing)
        }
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
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::Record(RecordError::IdentityTokenMissing)
        }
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
fn text_object_has_no_attached_service_code() {
    let body = r#"{"error":{"code":"denied","message":"secret"}}"#;
    let error = grant(403, Some("text/plain"), body).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: None,
            source: PasswordTokenError::OAuth { code: None, .. },
        }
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

#[rstest]
#[case::binary("application/octet-stream")]
#[case::charset("application/json; charset=utf-32")]
fn empty_binary_skips_media_check(#[case] media: &str) {
    assert!(matches!(
        grant(401, Some(media), ""),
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
    let access = grant(499, Some("text/plain"), &body).unwrap();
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
        UsernamePasswordError::Token(PasswordTokenError::Record(RecordError::ClaimMissing {
            claim: "sub"
        }))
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
    let access = with_default(subscriber, || {
        request_token(
            &*fixture.transport,
            &*fixture.clock,
            &authority(),
            &credentials,
        )
    })
    .unwrap();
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

    fn send_grant(&self, request: &HttpRequest, clock: &dyn Clock) -> io::Result<GrantReply> {
        let first = self.send(request)?;
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("2"));
        let delay = retry_delay(
            first.status,
            &headers,
            clock.now_unix_seconds(),
            Duration::ZERO,
        )?;
        if delay != Some(Duration::from_secs(2)) || clock.now_unix_seconds() != NOW {
            return Err(io::Error::other("expected retry using provider clock"));
        }
        self.clock.set(NOW + 2);
        let reply = self.send(request)?;
        Ok(GrantReply {
            status: reply.status,
            content_type: None,
            body: SecretSlice::from(reply.body.expose_secret().as_bytes().to_vec()),
        })
    }
}

fn delayed_grant() -> (Fixture, RetriedPost) {
    let body = with_identity(
        r#"{"aud":"client","exp":1699999881,"nbf":1700000121,"iss":"https://issuer/t","upn":"user","sub":"subject"}"#,
    );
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
            request_token(&transport, &*fixture.clock, &authority(), &credentials)
        });
        assert_eq!(result.unwrap().expires_in, 900);
    } else {
        let provider =
            UsernamePasswordProvider::new(&credentials, None, Arc::new(transport), fixture.clock)
                .unwrap();
        let access = with_default(subscriber, || provider.token()).unwrap();
        assert_eq!(access.expires_on, NOW + 900);
    }
    assert_eq!(fixture.transport.posts().len(), 2);
    assert_expired_only(&capture);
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
#[case::explicit(400, "retry-after", "1.25", Some(1250))]
#[case::separator(429, "retry-after", "1_2.5", Some(12500))]
#[case::fraction(429, "retry-after", "0.1_2", Some(120))]
#[case::negative(429, "retry-after", "-2", Some(1600))]
#[case::date(400, "retry-after", "Tue, 14 Nov 2023 22:13:23 GMT", Some(3000))]
#[case::obsolete(429, "retry-after", "Tuesday, 14-Nov-23 22:13:23 GMT", Some(3000))]
#[case::asctime(429, "retry-after", "Tue Nov 14 22:13:23 2023", Some(3000))]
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
#[case::offset(429, "retry-after", "Tuesday, 14-Nov-23 22:13:23 +0000", Some(3000))]
#[case::east(429, "retry-after", "Tuesday, 14-Nov-23 23:13:23 +0100", Some(3000))]
#[case::exponent(429, "retry-after", "1e-1", Some(100))]
#[case::positive(429, "retry-after", "+1.25e+0", Some(1250))]
#[case::point(429, "retry-after", ".5", Some(500))]
fn grant_retry_policy(
    #[case] status: u16,
    #[case] name: &'static str,
    #[case] value: &str,
    #[case] delay: Option<u64>,
) {
    let mut headers = HeaderMap::new();
    headers.insert(name, HeaderValue::from_str(value).unwrap());
    assert_eq!(GRANT_BACKOFF_MS, [0_u64, 1600, 3200]);
    assert_eq!(
        retry_delay(
            status,
            &headers,
            NOW,
            Duration::from_millis(GRANT_BACKOFF_MS[1])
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
    let delay = retry_delay(429, &headers, NOW, Duration::ZERO).unwrap();
    assert_eq!(delay, Some(Duration::from_millis(expected)));
}
