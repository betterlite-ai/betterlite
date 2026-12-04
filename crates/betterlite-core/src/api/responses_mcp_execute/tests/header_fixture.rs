#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::responses_mcp_execute::logging::LogRequest;
use crate::api::responses_parameters::mcp_headers::McpHeaders;

pub(super) fn inbound_headers() -> McpHeaders {
    McpHeaders {
        auth_header: Some(SecretString::from("upstream")),
        server_auth_headers: Some(BTreeMap::from([(
            "server".to_owned(),
            BTreeMap::from([(
                "authorization".to_owned(),
                SecretString::from("server-secret"),
            )]),
        )])),
        oauth2_headers: Some(BTreeMap::from([(
            "server".to_owned(),
            SecretString::from("oauth-secret"),
        )])),
        raw_headers: Some(raw_headers()),
    }
}

fn raw_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("host".to_owned(), "attacker".to_owned()),
        (
            "x-mcp-server-authorization".to_owned(),
            "private".to_owned(),
        ),
        ("x-custom".to_owned(), "custom-secret".to_owned()),
        ("x-upstream".to_owned(), "upstream-secret".to_owned()),
        (
            "litellm-disable-message-redaction".to_owned(),
            "true".to_owned(),
        ),
        ("cookie".to_owned(), "session".to_owned()),
        ("x-trace".to_owned(), "visible".to_owned()),
    ])
}

pub(super) fn assert_forwarded(actual: &McpHeaders, expected: &McpHeaders) {
    assert_eq!(actual.raw_headers, expected.raw_headers);
    assert_eq!(
        actual.auth_header.as_ref().unwrap().expose_secret(),
        "upstream"
    );
    assert_eq!(
        actual.server_auth_headers.as_ref().unwrap()["server"]["authorization"].expose_secret(),
        "server-secret"
    );
    assert_eq!(
        actual.oauth2_headers.as_ref().unwrap()["server"].expose_secret(),
        "oauth-secret"
    );
}

pub(super) fn assert_redacted(log: &LogRequest) {
    let Json::Object(metadata) = &log.data["metadata"] else {
        panic!("metadata missing")
    };
    assert_eq!(
        metadata["headers"],
        serde_json::from_str(r#"{"cookie":"***REDACTED***","x-trace":"visible"}"#).unwrap()
    );
    assert_eq!(
        log.data["litellm_call_id"],
        Json::Text("log-call".to_owned())
    );
    assert_eq!(
        log.data["call_type"],
        Json::Text("call_mcp_tool".to_owned())
    );
    assert_eq!(log.data["model"], Json::Text("MCP: server-tool".to_owned()));
}
