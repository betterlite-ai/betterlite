#![cfg(test)]

use super::{dcr_fault_detail, render_token_fault};
use crate::faults::types::{RefusalStatus, ReportedCode, UpstreamOAuthFault};
use rstest::rstest;

#[rstest]
#[case::client("invalid_client", 401)]
#[case::unauthorized("unauthorized_client", 400)]
#[case::grant("invalid_grant", 400)]
fn caller_reply(#[case] code: &str, #[case] status: u16) {
    let fault = UpstreamOAuthFault::CallerRejected {
        code: code.to_owned(),
        description: Some("detail".to_owned()),
        error_uri: Some("uri".to_owned()),
    };
    let reply = render_token_fault(&fault);
    assert_eq!(reply.status, status);
    assert_eq!(
        serde_json::to_string(&reply.body).unwrap(),
        format!(r#"{{"error":"{code}","error_description":"detail","error_uri":"uri"}}"#)
    );
    assert_eq!(
        reply.headers,
        [("Cache-Control", "no-store"), ("Pragma", "no-cache")]
    );
    assert_eq!(dcr_fault_detail(&fault), (400, format!("{code}: detail")));
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(String::new()))]
fn omits_empty_fields(#[case] field: Option<String>) {
    let fault = UpstreamOAuthFault::CallerRejected {
        code: "other".to_owned(),
        description: field.clone(),
        error_uri: field,
    };
    assert_eq!(
        serde_json::to_string(&render_token_fault(&fault).body).unwrap(),
        r#"{"error":"other"}"#
    );
    assert_eq!(dcr_fault_detail(&fault), (400, "other".to_owned()));
}

#[rstest]
#[case::gateway(UpstreamOAuthFault::GatewayRejected { code: "invalid_client".to_owned() }, 502, "server_error", "the upstream authorization server rejected the gateway's configured client credentials (invalid_client); verify the MCP server's client_id and client_secret", 502)]
#[case::target(UpstreamOAuthFault::GatewayRejected { code: "invalid_target".to_owned() }, 502, "server_error", "the upstream authorization server rejected the request (invalid_target); it did not accept this server's RFC 8707 resource indicator. Set upstream_resource on the MCP server to the resource identifier the authorization server expects, or unset it if that authorization server does not support resource indicators", 502)]
#[case::server(UpstreamOAuthFault::UpstreamReported { code: ReportedCode::ServerError }, 502, "server_error", "the upstream authorization server reported an internal error", 502)]
#[case::temporary(UpstreamOAuthFault::UpstreamReported { code: ReportedCode::TemporarilyUnavailable }, 503, "temporarily_unavailable", "the upstream authorization server is temporarily unavailable; retry shortly", 503)]
#[case::protocol(UpstreamOAuthFault::ProtocolFault { note: "note".to_owned() }, 502, "server_error", "note", 502)]
fn fault_reply(
    #[case] fault: UpstreamOAuthFault,
    #[case] status: u16,
    #[case] error: &str,
    #[case] description: &str,
    #[case] dcr_status: u16,
) {
    let reply = render_token_fault(&fault);
    assert_eq!(reply.status, status);
    assert_eq!(reply.body.error, error);
    assert_eq!(reply.body.error_description.as_deref(), Some(description));
    assert_eq!(reply.body.error_uri, None);
    assert_eq!(
        reply.headers,
        [("Cache-Control", "no-store"), ("Pragma", "no-cache")]
    );
    assert_eq!(
        dcr_fault_detail(&fault),
        (dcr_status, description.to_owned())
    );
}

#[rstest]
#[case::unauthorized(RefusalStatus::Unauthorized, 401)]
#[case::forbidden(RefusalStatus::Forbidden, 403)]
fn refusal_reply(#[case] status: RefusalStatus, #[case] http: u16) {
    let fault = UpstreamOAuthFault::RegistrationRefused { status };
    let description = format!(
        "the upstream authorization server refused dynamic client registration (HTTP {http}). This provider may require a pre-registered OAuth client. Configure client_id and, if required by the provider, client_secret for this MCP server to skip dynamic registration"
    );
    let reply = render_token_fault(&fault);
    assert_eq!(reply.status, 400);
    assert_eq!(reply.body.error, "unauthorized_client");
    assert_eq!(reply.body.error_description, Some(description.clone()));
    assert_eq!(reply.body.error_uri, None);
    assert_eq!(
        reply.headers,
        [("Cache-Control", "no-store"), ("Pragma", "no-cache")]
    );
    assert_eq!(dcr_fault_detail(&fault), (403, description));
}
