#![cfg(test)]

use super::OauthFaultRenderer;
use crate::mcp::dcr_flows::{CredentialSource, FaultRenderer as _, UpstreamReply};
use crate::mcp::oauth_routes::ports::FlowBody;
use betterlite_models::decisions::Json;
use rstest::rstest;

#[rstest]
#[case::grant(
    "invalid_grant",
    CredentialSource::GatewayStored,
    400,
    true,
    "invalid_grant"
)]
#[case::caller(
    "invalid_client",
    CredentialSource::CallerSupplied,
    401,
    false,
    "invalid_client"
)]
#[case::stored(
    "invalid_client",
    CredentialSource::GatewayStored,
    502,
    false,
    "server_error"
)]
#[case::server(
    "server_error",
    CredentialSource::CallerSupplied,
    502,
    false,
    "server_error"
)]
fn token_adapter(
    #[case] code: &str,
    #[case] source: CredentialSource,
    #[case] status: u16,
    #[case] invalid_grant: bool,
    #[case] wire: &str,
) {
    let reply = UpstreamReply {
        status: 500,
        body: format!(r#"{{"error":"{code}","error_description":"detail","error_uri":"uri"}}"#),
        content_type: None,
    };
    let outcome = OauthFaultRenderer.token_rejection(&reply, source, "server");
    assert_eq!(outcome.invalid_grant, invalid_grant);
    assert_eq!(outcome.reply.status.as_u16(), status);
    assert_eq!(
        outcome.reply.headers.get("cache-control").unwrap(),
        "no-store"
    );
    assert_eq!(outcome.reply.headers.get("pragma").unwrap(), "no-cache");
    let FlowBody::Json(body) = outcome.reply.body else {
        panic!("expected JSON")
    };
    let Json::Object(fields) = body else {
        panic!("expected object")
    };
    assert_eq!(fields.get("error"), Some(&Json::Text(wire.to_owned())));
    if status < 500 {
        assert_eq!(
            fields.get("error_description"),
            Some(&Json::Text("detail".to_owned()))
        );
        assert_eq!(fields.get("error_uri"), Some(&Json::Text("uri".to_owned())));
    } else {
        assert!(!fields.contains_key("error_uri"));
    }
}

#[test]
fn dcr_and_protocol_adapters() {
    let reply = UpstreamReply {
        status: 401,
        body: r#"{"error":"invalid_client","error_description":"detail"}"#.to_owned(),
        content_type: None,
    };
    assert_eq!(
        OauthFaultRenderer.dcr_rejection(&reply, "server"),
        (400, Json::Text("invalid_client: detail".to_owned()))
    );
    let protocol = OauthFaultRenderer.protocol_fault("bad contract");
    assert_eq!(protocol.status.as_u16(), 502);
    assert_eq!(protocol.headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(protocol.headers.get("pragma").unwrap(), "no-cache");
    let FlowBody::Json(body) = protocol.body else {
        panic!("expected JSON")
    };
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        r#"{"error":"server_error","error_description":"bad contract"}"#
    );
}

#[test]
fn token_without_details() {
    let reply = UpstreamReply {
        status: 403,
        body: r#"{"error":"unauthorized_client"}"#.to_owned(),
        content_type: Some("application/json".to_owned()),
    };
    let outcome =
        OauthFaultRenderer.token_rejection(&reply, CredentialSource::CallerSupplied, "server");
    assert!(!outcome.invalid_grant);
    assert_eq!(outcome.reply.status.as_u16(), 400);
    let FlowBody::Json(body) = outcome.reply.body else {
        panic!("expected JSON")
    };
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        r#"{"error":"unauthorized_client"}"#
    );
}
