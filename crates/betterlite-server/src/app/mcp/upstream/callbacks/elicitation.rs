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
use rmcp::service::{OriginatingRequestId, PeerRequestOptions, RequestContext};
use rmcp::{Peer, RoleServer, ServiceError};
use tokio::task::JoinError;
use tokio::time::{error::Elapsed, timeout};
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

pub(super) struct Downstream {
    peer: Peer<RoleServer>,
    origin: OriginatingRequestId,
    timeout: Duration,
    tracker: TaskTracker,
}

// The SDK polls the callback on another task. Snapshot the session and its modes at client creation.
pub(super) fn capture(
    deadline: Duration,
    tracker: &TaskTracker,
) -> CapturedElicitation<Downstream> {
    let session = Context::map_current(|context| {
        let operation = context.get::<RequestContext<RoleServer>>()?;
        Some(Downstream {
            peer: operation.peer.clone(),
            origin: OriginatingRequestId(operation.id.clone()),
            timeout: deadline,
            tracker: tracker.clone(),
        })
    });
    let capabilities = session
        .as_ref()
        .and_then(|host| host.peer.peer_info())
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
        session,
        capabilities,
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RelayError {
    #[error("invalid MCP elicitation payload")]
    Payload(#[from] serde_json::Error),
    #[error("downstream MCP elicitation failed")]
    Request(#[from] ServiceError),
    #[error("downstream MCP elicitation timed out")]
    Timeout(#[from] Elapsed),
    #[error("MCP elicitation task failed")]
    Task(#[from] JoinError),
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
        let mut envelope = ElicitRequest::new(input);
        envelope.extensions.insert(self.origin.clone());
        let request = ServerRequest::ElicitRequest(envelope);
        let peer = self.peer.clone();
        let options = PeerRequestOptions::with_timeout(self.timeout);
        // On the callback task rmcp would overwrite the downstream origin with the upstream request ID.
        let exchange = AbortOnDropHandle::new(self.tracker.spawn(async move {
            let sent = peer.send_request_with_option(request, options).await?;
            sent.await_response().await
        }));
        // The SDK's response timeout still waits for cancellation delivery on a congested transport.
        let result = timeout(self.timeout, exchange).await??;
        let ClientResult::ElicitResult(answer) = result? else {
            return Err(RelayError::Unexpected);
        };
        Ok(serde_json::from_slice(&serde_json::to_vec(&answer)?)?)
    }
}
