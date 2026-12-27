use std::time::Duration;

use betterlite_mcp::request_context::elicitation::{
    DownstreamElicitSession, ElicitRequestParams, ElicitResult,
};
use betterlite_mcp::request_context::legacy_callbacks::CapturedElicitation;
use betterlite_mcp::wire_compat::capabilities::policy::{
    ClientCapabilities, ElicitationCapability,
};
use betterlite_prompts::arguments::json::Object;
use opentelemetry::Context;
use rmcp::model::{ClientResult, ElicitRequest, ElicitRequestParams as Params, ServerRequest};
use rmcp::service::PeerRequestOptions;
use rmcp::{Peer, RoleServer, ServiceError};

pub(super) struct Downstream {
    peer: Peer<RoleServer>,
    timeout: Duration,
}

// The SDK polls the callback on another task. Snapshot the session and its modes at client creation.
pub(super) fn capture(timeout: Duration) -> CapturedElicitation<Downstream> {
    let active = Context::map_current(|context| context.get::<Peer<RoleServer>>().cloned());
    let capabilities = active
        .as_ref()
        .and_then(Peer::peer_info)
        .map(|info| ClientCapabilities {
            elicitation: info.capabilities.elicitation.as_ref().map(|modes| {
                ElicitationCapability {
                    form: modes.form.as_ref().map(|_| Object::new()),
                    url: modes.url.as_ref().map(|_| Object::new()),
                }
            }),
            experimental: None,
            extensions: None,
            sampling: None,
            roots: None,
            tasks: None,
        });
    CapturedElicitation {
        session: active.map(|peer| Downstream { peer, timeout }),
        capabilities,
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RelayError {
    #[error("invalid MCP elicitation payload")]
    Payload(#[from] serde_json::Error),
    #[error("downstream MCP elicitation failed")]
    Request(#[from] ServiceError),
    #[error("expected an elicitation response from the downstream MCP client")]
    Unexpected,
}

impl DownstreamElicitSession for Downstream {
    type Error = RelayError;

    async fn elicit(&self, params: &ElicitRequestParams) -> Result<ElicitResult, Self::Error> {
        let input = match params {
            ElicitRequestParams::Form(form) => Params::FormElicitationParams {
                meta: None,
                message: form.message.clone(),
                requested_schema: serde_json::from_slice(&serde_json::to_vec(
                    &form.requested_schema,
                )?)?,
            },
            ElicitRequestParams::Url(link) => Params::UrlElicitationParams {
                meta: None,
                message: link.message.clone(),
                url: link.url.clone(),
                elicitation_id: link.elicitation_id.clone().unwrap_or_default(),
            },
        };
        let request = ServerRequest::ElicitRequest(ElicitRequest::new(input));
        let options = PeerRequestOptions::with_timeout(self.timeout);
        let pending = self.peer.send_request_with_option(request, options).await?;
        let ClientResult::ElicitResult(answer) = pending.await_response().await? else {
            return Err(RelayError::Unexpected);
        };
        Ok(serde_json::from_slice(&serde_json::to_vec(&answer)?)?)
    }
}
