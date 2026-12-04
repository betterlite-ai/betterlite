use serde::Serialize;

use super::types::{RefusalStatus, ReportedCode, UpstreamOAuthFault};
use crate::oauth_resource::challenge::TOKEN_NO_CACHE_HEADERS;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TokenFaultBody {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_uri: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TokenFaultReply {
    pub status: u16,
    pub body: TokenFaultBody,
    pub headers: [(&'static str, &'static str); 2],
}

#[must_use]
pub fn gateway_rejected_description(code: &str) -> String {
    if code == "invalid_target" {
        "the upstream authorization server rejected the request (invalid_target); it did not accept this server's RFC 8707 resource indicator. Set upstream_resource on the MCP server to the resource identifier the authorization server expects, or unset it if that authorization server does not support resource indicators".to_owned()
    } else {
        format!(
            "the upstream authorization server rejected the gateway's configured client credentials ({code}); verify the MCP server's client_id and client_secret"
        )
    }
}

const fn reported_detail(code: ReportedCode) -> (u16, &'static str, &'static str) {
    match code {
        ReportedCode::ServerError => (
            502,
            "server_error",
            "the upstream authorization server reported an internal error",
        ),
        ReportedCode::TemporarilyUnavailable => (
            503,
            "temporarily_unavailable",
            "the upstream authorization server is temporarily unavailable; retry shortly",
        ),
    }
}

#[must_use]
pub fn registration_description(status: RefusalStatus) -> String {
    let http = match status {
        RefusalStatus::Unauthorized => 401_u16,
        RefusalStatus::Forbidden => 403_u16,
    };
    format!(
        "the upstream authorization server refused dynamic client registration (HTTP {http}). This provider may require a pre-registered OAuth client. Configure client_id and, if required by the provider, client_secret for this MCP server to skip dynamic registration"
    )
}

#[must_use]
pub fn render_token_fault(fault: &UpstreamOAuthFault) -> TokenFaultReply {
    let (status, error, description, uri) = token_fields(fault);
    TokenFaultReply {
        status,
        body: TokenFaultBody {
            error,
            error_description: description,
            error_uri: uri,
        },
        headers: TOKEN_NO_CACHE_HEADERS,
    }
}

fn token_fields(fault: &UpstreamOAuthFault) -> (u16, String, Option<String>, Option<String>) {
    match fault {
        UpstreamOAuthFault::CallerRejected {
            code,
            description,
            error_uri,
        } => (
            if code == "invalid_client" { 401 } else { 400 },
            code.clone(),
            description.clone().filter(|text| !text.is_empty()),
            error_uri.clone().filter(|text| !text.is_empty()),
        ),
        UpstreamOAuthFault::RegistrationRefused { status } => (
            400,
            "unauthorized_client".to_owned(),
            Some(registration_description(*status)),
            None,
        ),
        UpstreamOAuthFault::UpstreamReported { code } => {
            let (http, wire_code, text) = reported_detail(*code);
            (http, wire_code.to_owned(), Some(text.to_owned()), None)
        }
        UpstreamOAuthFault::GatewayRejected { .. } | UpstreamOAuthFault::ProtocolFault { .. } => {
            let (http, description) = dcr_fault_detail(fault);
            (http, "server_error".to_owned(), Some(description), None)
        }
    }
}

#[must_use]
pub fn dcr_fault_detail(fault: &UpstreamOAuthFault) -> (u16, String) {
    match fault {
        UpstreamOAuthFault::CallerRejected {
            code,
            description,
            error_uri: _,
        } => {
            let detail = match description.as_deref().filter(|text| !text.is_empty()) {
                Some(text) => format!("{code}: {text}"),
                None => code.clone(),
            };
            (400, detail)
        }
        UpstreamOAuthFault::GatewayRejected { code } => (502, gateway_rejected_description(code)),
        UpstreamOAuthFault::UpstreamReported { code } => {
            let (status, _wire_code, text) = reported_detail(*code);
            (status, text.to_owned())
        }
        UpstreamOAuthFault::RegistrationRefused { status } => {
            (403, registration_description(*status))
        }
        UpstreamOAuthFault::ProtocolFault { note } => (502, note.clone()),
    }
}

mod tests;
