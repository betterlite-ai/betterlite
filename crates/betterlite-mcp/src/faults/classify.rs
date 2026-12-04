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
    let fields = read_fields(reply.body);
    match bounded_field(fields.error) {
        Some(code) => assign_blame(
            code,
            bounded_field(fields.error_description),
            bounded_field(fields.error_uri),
            source,
            log_context,
        ),
        None => {
            log_contract("token", reply, log_context);
            UpstreamOAuthFault::ProtocolFault {
                note: format!("upstream token endpoint returned HTTP {}", reply.status),
            }
        }
    }
}

#[must_use]
pub fn classify_dcr_rejection(reply: RejectedReply<'_>, log_context: &str) -> UpstreamOAuthFault {
    let fields = read_fields(reply.body);
    if let Some(code) = bounded_field(fields.error) {
        return assign_blame(
            code,
            bounded_field(fields.error_description),
            None,
            CredentialSource::CallerSupplied,
            log_context,
        );
    }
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

mod tests;
