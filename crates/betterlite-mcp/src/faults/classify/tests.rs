#![cfg(test)]

use super::{RejectedReply, classify_dcr_rejection, classify_token_rejection};
use crate::faults::types::{CredentialSource, RefusalStatus, ReportedCode, UpstreamOAuthFault};
use rstest::rstest;
use std::fs;
use std::io;
use std::str;
use std::sync::{Arc, Mutex};
use tracing::subscriber::set_default;

#[rstest]
#[case::invalid("not json")]
#[case::array("[]")]
#[case::tuple(r#"["code","description","uri"]"#)]
#[case::null("null")]
#[case::number("42")]
#[case::missing("{}")]
#[case::empty(r#"{"error":""}"#)]
#[case::wrong(r#"{"error":3}"#)]
#[case::null_field(r#"{"error":null}"#)]
fn absent_contract(#[case] body: &str) {
    let reply = RejectedReply { status: 418, body };
    assert_eq!(
        classify_token_rejection(reply, CredentialSource::CallerSupplied, "test"),
        UpstreamOAuthFault::ProtocolFault {
            note: "upstream token endpoint returned HTTP 418".to_owned()
        }
    );
    assert_eq!(
        classify_dcr_rejection(reply, "test"),
        UpstreamOAuthFault::ProtocolFault {
            note: "upstream registration failed with HTTP 418".to_owned()
        }
    );
}

#[rstest]
#[case::unauthorized(401, RefusalStatus::Unauthorized)]
#[case::forbidden(403, RefusalStatus::Forbidden)]
fn registration_refused(#[case] status: u16, #[case] refusal: RefusalStatus) {
    assert_eq!(
        classify_dcr_rejection(
            RejectedReply {
                status,
                body: "bad"
            },
            "test"
        ),
        UpstreamOAuthFault::RegistrationRefused { status: refusal }
    );
}

#[rstest]
#[case::stored_client("invalid_client", CredentialSource::GatewayStored, true)]
#[case::stored_unauthorized("unauthorized_client", CredentialSource::GatewayStored, true)]
#[case::caller_client("invalid_client", CredentialSource::CallerSupplied, false)]
#[case::caller_unauthorized("unauthorized_client", CredentialSource::CallerSupplied, false)]
#[case::target("invalid_target", CredentialSource::CallerSupplied, true)]
#[case::stored_target("invalid_target", CredentialSource::GatewayStored, true)]
#[case::grant("invalid_grant", CredentialSource::GatewayStored, false)]
#[case::unknown("vendor_error", CredentialSource::CallerSupplied, false)]
fn assigns_blame(#[case] code: &str, #[case] source: CredentialSource, #[case] gateway: bool) {
    let body = format!(r#"{{"error":"{code}","error_description":"detail","error_uri":"uri"}}"#);
    let actual = classify_token_rejection(
        RejectedReply {
            status: 500,
            body: &body,
        },
        source,
        "test",
    );
    let expected = if gateway {
        UpstreamOAuthFault::GatewayRejected {
            code: code.to_owned(),
        }
    } else {
        UpstreamOAuthFault::CallerRejected {
            code: code.to_owned(),
            description: Some("detail".to_owned()),
            error_uri: Some("uri".to_owned()),
        }
    };
    assert_eq!(actual, expected);
}

#[rstest]
#[case::server("server_error", ReportedCode::ServerError)]
#[case::temporary("temporarily_unavailable", ReportedCode::TemporarilyUnavailable)]
fn upstream_blame(#[case] code: &str, #[case] reported: ReportedCode) {
    let body = format!(r#"{{"error":"{code}"}}"#);
    let reply = RejectedReply {
        status: 400,
        body: &body,
    };
    assert_eq!(
        classify_token_rejection(reply, CredentialSource::GatewayStored, "test"),
        UpstreamOAuthFault::UpstreamReported { code: reported }
    );
    assert_eq!(
        classify_dcr_rejection(reply, "test"),
        UpstreamOAuthFault::UpstreamReported { code: reported }
    );
}

#[rstest]
#[case::below(499)]
#[case::at(500)]
#[case::above(501)]
fn unicode_fields(#[case] length: usize) {
    let value = "\u{e9}".repeat(length);
    let body =
        format!(r#"{{"error":"{value}","error_description":"{value}","error_uri":"{value}"}}"#);
    let bounded = "\u{e9}".repeat(length.min(500));
    assert_eq!(
        classify_token_rejection(
            RejectedReply {
                status: 401,
                body: &body
            },
            CredentialSource::CallerSupplied,
            "test"
        ),
        UpstreamOAuthFault::CallerRejected {
            code: bounded.clone(),
            description: Some(bounded.clone()),
            error_uri: Some(bounded)
        }
    );
}

#[rstest]
#[case::empty("\"\"")]
#[case::null("null")]
#[case::wrong("[]")]
fn optional_fields(#[case] value: &str) {
    let body =
        format!(r#"{{"error":"invalid_client","error_description":{value},"error_uri":{value}}}"#);
    let expected = UpstreamOAuthFault::CallerRejected {
        code: "invalid_client".to_owned(),
        description: None,
        error_uri: None,
    };
    let reply = RejectedReply {
        status: 403,
        body: &body,
    };
    assert_eq!(
        classify_token_rejection(reply, CredentialSource::CallerSupplied, "test"),
        expected
    );
    assert_eq!(classify_dcr_rejection(reply, "test"), expected);
}

#[test]
fn dcr_discards_uri() {
    let reply = RejectedReply {
        status: 401,
        body: r#"{"error":"invalid_client","error_description":"why","error_uri":"ignored"}"#,
    };
    assert_eq!(
        classify_dcr_rejection(reply, "test"),
        UpstreamOAuthFault::CallerRejected {
            code: "invalid_client".to_owned(),
            description: Some("why".to_owned()),
            error_uri: None
        }
    );
}

fn replay_corpus() -> Vec<(UpstreamOAuthFault, UpstreamOAuthFault)> {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/fuzz/corpus/oauth_fault_body");
    let mut faults = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        if let Ok(body) = str::from_utf8(&bytes) {
            let reply = RejectedReply { status: 401, body };
            faults.push((
                classify_token_rejection(reply, CredentialSource::GatewayStored, "corpus"),
                classify_dcr_rejection(reply, "corpus"),
            ));
        }
    }
    faults
}

#[test]
fn replays_fault_corpus() {
    let faults = replay_corpus();
    assert!(!faults.is_empty());
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[rstest]
#[case::target(
    r#"{"error":"invalid_target"}"#,
    "MCP server server: the upstream authorization server rejected the request with invalid_target, meaning it did not accept the RFC 8707 resource indicator for this request. Set upstream_resource on this server to the exact resource identifier the authorization server expects (or to 'auto' to send the server's own canonical url); if it is already set and the authorization server does not support resource indicators, unset it and express the target audience through scopes instead"
)]
#[case::credential(
    r#"{"error":"invalid_client","error_description":"detail"}"#,
    "MCP server server: upstream authorization server rejected the gateway's configured client credentials (invalid_client): detail"
)]
#[case::no_description(
    r#"{"error":"unauthorized_client"}"#,
    "MCP server server: upstream authorization server rejected the gateway's configured client credentials (unauthorized_client): <no description>"
)]
fn warns_for_gateway(#[case] body: &str, #[case] expected: &str) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_level(false)
        .with_max_level(tracing::Level::WARN)
        .with_target(false)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = set_default(subscriber);
    let _fault = classify_token_rejection(
        RejectedReply { status: 400, body },
        CredentialSource::GatewayStored,
        "server",
    );
    assert_eq!(
        String::from_utf8(captured.0.lock().unwrap().clone()).unwrap(),
        format!("{expected}\n")
    );
}

#[test]
fn warns_with_bounded_body() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_level(false)
        .with_max_level(tracing::Level::WARN)
        .with_target(false)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = set_default(subscriber);
    let body = "\u{8a9e}".repeat(501);
    let reply = RejectedReply {
        status: 418,
        body: &body,
    };
    let _token = classify_token_rejection(reply, CredentialSource::CallerSupplied, "server");
    let _dcr = classify_dcr_rejection(reply, "server");
    let excerpt = "\u{8a9e}".repeat(500);
    assert_eq!(
        String::from_utf8(captured.0.lock().unwrap().clone()).unwrap(),
        format!(
            "MCP upstream token endpoint (server) returned HTTP 418 outside the OAuth error contract (first 500 chars): {excerpt}\nMCP upstream registration endpoint (server) returned HTTP 418 outside the OAuth error contract (first 500 chars): {excerpt}\n"
        )
    );
}

#[test]
fn expected_rejections_are_quiet() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .finish();
    let _guard = set_default(subscriber);
    let _refused = classify_dcr_rejection(
        RejectedReply {
            status: 403,
            body: "bad",
        },
        "server",
    );
    let _caller = classify_token_rejection(
        RejectedReply {
            status: 500,
            body: r#"{"error":"invalid_grant"}"#,
        },
        CredentialSource::CallerSupplied,
        "server",
    );
    assert!(captured.0.lock().unwrap().is_empty());
}

#[test]
fn whitespace_and_escaped_fields() {
    let reply = RejectedReply {
        status: 400,
        body: " \r\n\t{\"error\":\"invalid_grant\",\"error_description\":\"\\u00e9\",\"error_uri\":\" \"}",
    };
    assert_eq!(
        classify_token_rejection(reply, CredentialSource::CallerSupplied, "test"),
        UpstreamOAuthFault::CallerRejected {
            code: "invalid_grant".to_owned(),
            description: Some("\u{e9}".to_owned()),
            error_uri: Some(" ".to_owned())
        }
    );
}
