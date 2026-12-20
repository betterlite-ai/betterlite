use serde::Deserialize;
use serde_json::value::RawValue;

use super::types::{
    CredentialSource, GATEWAY_CAPABILITY_CODES, GATEWAY_CREDENTIAL_CODES, MAX_WIRE_FIELD_CHARS,
    RefusalStatus, ReportedCode, UpstreamOAuthFault,
};

#[derive(Clone, Copy, Debug)]
pub struct RejectedReply<'body> {
    pub status: u16,
    pub body: &'body str,
}

#[derive(Default, Deserialize)]
struct Fields<'body> {
    #[serde(borrow)]
    error: Option<&'body RawValue>,
    #[serde(borrow)]
    error_description: Option<&'body RawValue>,
    #[serde(borrow)]
    error_uri: Option<&'body RawValue>,
}

fn read_fields(body: &str) -> Fields<'_> {
    if body.trim_start().starts_with('{') {
        serde_json::from_str(body).unwrap_or_default()
    } else {
        Fields::default()
    }
}

fn bounded_field(raw: Option<&RawValue>) -> Option<String> {
    let text = serde_json::from_str::<String>(raw?.get()).ok()?;
    if text.is_empty() {
        None
    } else {
        Some(text.chars().take(MAX_WIRE_FIELD_CHARS).collect())
    }
}

fn assign_blame(
    code: String,
    description: Option<String>,
    error_uri: Option<String>,
    source: CredentialSource,
    log_context: &str,
) -> UpstreamOAuthFault {
    match code.as_str() {
        "server_error" => {
            return UpstreamOAuthFault::UpstreamReported {
                code: ReportedCode::ServerError,
            };
        }
        "temporarily_unavailable" => {
            return UpstreamOAuthFault::UpstreamReported {
                code: ReportedCode::TemporarilyUnavailable,
            };
        }
        _ => {}
    }
    if GATEWAY_CAPABILITY_CODES.contains(&code.as_str()) {
        tracing::warn!(
            "MCP server {log_context}: the upstream authorization server rejected the request with invalid_target, meaning it did not accept the RFC 8707 resource indicator for this request. Set upstream_resource on this server to the exact resource identifier the authorization server expects (or to 'auto' to send the server's own canonical url); if it is already set and the authorization server does not support resource indicators, unset it and express the target audience through scopes instead"
        );
        return UpstreamOAuthFault::GatewayRejected { code };
    }
    if source == CredentialSource::GatewayStored
        && GATEWAY_CREDENTIAL_CODES.contains(&code.as_str())
    {
        tracing::warn!(
            "MCP server {log_context}: upstream authorization server rejected the gateway's configured client credentials ({code}): {}",
            description.as_deref().unwrap_or("<no description>")
        );
        return UpstreamOAuthFault::GatewayRejected { code };
    }
    UpstreamOAuthFault::CallerRejected {
        code,
        description,
        error_uri,
    }
}

fn log_contract(endpoint: &str, reply: RejectedReply<'_>, context: &str) {
    let excerpt: String = reply.body.chars().take(MAX_WIRE_FIELD_CHARS).collect();
    tracing::warn!(
        "MCP upstream {endpoint} endpoint ({context}) returned HTTP {} outside the OAuth error contract (first {MAX_WIRE_FIELD_CHARS} chars): {excerpt}",
        reply.status
    );
}

#[must_use]
pub fn classify_token_rejection(
    reply: RejectedReply<'_>,
    source: CredentialSource,
    log_context: &str,
) -> UpstreamOAuthFault {
    contract_fault(reply.body, Endpoint::Token(source), log_context).unwrap_or_else(|| {
        log_contract("token", reply, log_context);
        UpstreamOAuthFault::ProtocolFault {
            note: format!("upstream token endpoint returned HTTP {}", reply.status),
        }
    })
}

#[must_use]
pub fn classify_dcr_rejection(reply: RejectedReply<'_>, log_context: &str) -> UpstreamOAuthFault {
    contract_fault(reply.body, Endpoint::Registration, log_context)
        .unwrap_or_else(|| registration_refusal(reply, log_context))
}

fn registration_refusal(reply: RejectedReply<'_>, log_context: &str) -> UpstreamOAuthFault {
    match reply.status {
        401 => UpstreamOAuthFault::RegistrationRefused {
            status: RefusalStatus::Unauthorized,
        },
        403 => UpstreamOAuthFault::RegistrationRefused {
            status: RefusalStatus::Forbidden,
        },
        _ => {
            log_contract("registration", reply, log_context);
            UpstreamOAuthFault::ProtocolFault {
                note: format!("upstream registration failed with HTTP {}", reply.status),
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Endpoint {
    Token(CredentialSource),
    Registration,
}

fn contract_fault(body: &str, endpoint: Endpoint, context: &str) -> Option<UpstreamOAuthFault> {
    let fields = read_fields(body);
    let code = bounded_field(fields.error)?;
    let description = bounded_field(fields.error_description);
    let (source, uri) = match endpoint {
        Endpoint::Token(credentials) => (credentials, bounded_field(fields.error_uri)),
        Endpoint::Registration => (CredentialSource::CallerSupplied, None),
    };
    Some(assign_blame(code, description, uri, source, context))
}

mod tests;
