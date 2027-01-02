use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::systemone::DecisionsResponse;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::jev_classifier::settings::Transport;
use betterlite_router::jev_classifier::transport::decisions::decisions_request;
use betterlite_router::jev_classifier::transport::http::HttpJevTransport;
use betterlite_router::jev_classifier::transport::{
    JevCall, JevReply, JevTransport, JevTransportError,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;

const UNREADABLE: &str = "the adecisions answer is not a System One decisions response";

// _DecisionsRouter: the one router call RouterJevClassifierClient makes
#[async_trait]
pub trait DecisionsRouter: Send + Sync {
    async fn adecisions(&self, request: RequestMap) -> Result<GenericOutcome, GenericError>;
}

// RouterJevClassifierClient over the router a complexity router belongs to
pub struct RouterJevTransport {
    pub router: Arc<dyn DecisionsRouter>,
}

#[async_trait]
impl JevTransport for RouterJevTransport {
    async fn call(&self, call: JevCall<'_>) -> Result<JevReply, JevTransportError> {
        let JevCall::Decisions(dispatch) = call else {
            return Err(JevTransportError::Unsupported { kind: "http" });
        };
        let outcome = self
            .router
            .adecisions(decisions_request(dispatch)?)
            .await
            .map_err(|error| {
                if matches!(error.class(), ErrorClass::Timeout(_)) {
                    JevTransportError::Timeout
                } else {
                    JevTransportError::Failed {
                        message: error.to_string(),
                    }
                }
            })?;
        decisions_reply(outcome).map(|response| JevReply::Decisions(Box::new(response)))
    }
}

// DecisionsResponse.model_validate, with the hidden params the decisions executor carries beside the body
fn decisions_reply(outcome: GenericOutcome) -> Result<DecisionsResponse, JevTransportError> {
    let unreadable = |_error: serde_json::Error| JevTransportError::Failed {
        message: UNREADABLE.to_owned(),
    };
    let GenericOutcome::Json(body) = outcome else {
        return Err(JevTransportError::Failed {
            message: UNREADABLE.to_owned(),
        });
    };
    let text = serde_json::to_string(&body).map_err(unreadable)?;
    let mut response: DecisionsResponse = serde_json::from_str(&text).map_err(unreadable)?;
    response.hidden_params = match response.extra.shift_remove("_hidden_params") {
        Some(Json::Object(hidden)) => hidden,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            HiddenParams::new()
        }
    };
    Ok(response)
}

// _build_jev_client's two clients; the service holds the one its settings chose
pub enum JevClient {
    Router(RouterJevTransport),
    Http(HttpJevTransport),
}

impl JevClient {
    #[must_use]
    pub fn for_transport(
        transport: &Transport,
        router: Arc<dyn DecisionsRouter>,
        client: ProxiedClient,
    ) -> Self {
        match transport {
            Transport::Deployment { .. } => Self::Router(RouterJevTransport { router }),
            Transport::Http { .. } => Self::Http(HttpJevTransport { client }),
        }
    }
}

#[async_trait]
impl JevTransport for JevClient {
    async fn call(&self, call: JevCall<'_>) -> Result<JevReply, JevTransportError> {
        match self {
            Self::Router(router) => router.call(call).await,
            Self::Http(http) => http.call(call).await,
        }
    }
}
