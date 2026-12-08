use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use betterlite_mcp::faults::classify::{
    RejectedReply, classify_dcr_rejection, classify_token_rejection,
};
use betterlite_mcp::faults::render::{TokenFaultReply, dcr_fault_detail, render_token_fault};
use betterlite_mcp::faults::types::{CredentialSource as FaultSource, UpstreamOAuthFault};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::dcr_flows::{CredentialSource, FaultRenderer, TokenFaultOutcome, UpstreamReply};
use super::oauth_routes::ports::{FlowBody, FlowReply};

pub struct OauthFaultRenderer;

impl FaultRenderer for OauthFaultRenderer {
    fn dcr_rejection(&self, reply: &UpstreamReply, log_context: &str) -> (u16, Json) {
        let fault = classify_dcr_rejection(
            RejectedReply {
                status: reply.status,
                body: &reply.body,
            },
            log_context,
        );
        let (status, detail) = dcr_fault_detail(&fault);
        (status, Json::Text(detail))
    }

    fn token_rejection(
        &self,
        reply: &UpstreamReply,
        source: CredentialSource,
        log_context: &str,
    ) -> TokenFaultOutcome {
        let credentials = match source {
            CredentialSource::GatewayStored => FaultSource::GatewayStored,
            CredentialSource::CallerSupplied => FaultSource::CallerSupplied,
        };
        let fault = classify_token_rejection(
            RejectedReply {
                status: reply.status,
                body: &reply.body,
            },
            credentials,
            log_context,
        );
        TokenFaultOutcome {
            invalid_grant: matches!(&fault, UpstreamOAuthFault::CallerRejected { code, .. } if code == "invalid_grant"),
            reply: flow_reply(render_token_fault(&fault)),
        }
    }

    fn protocol_fault(&self, note: &str) -> FlowReply {
        flow_reply(render_token_fault(&UpstreamOAuthFault::ProtocolFault {
            note: note.to_owned(),
        }))
    }
}

fn flow_reply(reply: TokenFaultReply) -> FlowReply {
    let mut headers = HeaderMap::new();
    for (name, value) in reply.headers {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes())
                .unwrap_or(HeaderName::from_static("cache-control")),
            HeaderValue::from_static(value),
        );
    }
    let mut fields = IndexMap::new();
    fields.insert("error".to_owned(), Json::Text(reply.body.error));
    if let Some(description) = reply.body.error_description {
        fields.insert("error_description".to_owned(), Json::Text(description));
    }
    if let Some(uri) = reply.body.error_uri {
        fields.insert("error_uri".to_owned(), Json::Text(uri));
    }
    FlowReply {
        status: StatusCode::from_u16(reply.status).unwrap_or(StatusCode::BAD_GATEWAY),
        headers,
        body: FlowBody::Json(Json::Object(fields)),
    }
}

mod tests;
