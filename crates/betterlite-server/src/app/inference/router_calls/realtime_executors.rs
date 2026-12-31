pub(crate) mod tests;

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use super::CallExecutors;
use crate::api::realtime_routes::{
    RealtimeCallsData, RealtimeCallsDispatch, RealtimeCallsExchange, RealtimeFailure, RoutedCalls,
    UpstreamAnswer,
};
use crate::api::realtime_secret_routes::call::{Chosen, Operation, send};
use crate::api::realtime_secret_routes::errors::Route;
use crate::api::realtime_secret_routes::hooks::PassThroughHooks;
use crate::api::realtime_secret_routes::state::RouteState;
use crate::app::inference::google_sdk_call::converted;
use crate::state::ServerState;

pub(crate) const CALLS: &str = "arealtime_calls";

// MessagesCallSteps carries JSON objects, while the provider can return arbitrary bytes and a status.
#[derive(Serialize, Deserialize)]
pub(crate) struct Reply {
    pub(crate) status: u16,
    pub(crate) content_type: Option<String>,
    pub(crate) body: String,
}

enum RealtimeExecutor {
    WebRtc {
        transport: Arc<dyn RealtimeCallsDispatch>,
        timeout: f64,
    },
    Session {
        server: Weak<ServerState>,
        route: Route,
    },
}

pub(super) fn realtime_executors(state: &Arc<ServerState>) -> CallExecutors {
    let (transport, timeout) = state.realtime_transport();
    let calls = RealtimeExecutor::WebRtc { transport, timeout };
    let mut entries: CallExecutors = vec![(CALLS.to_owned(), Arc::new(calls))];
    for route in [Route::ClientSecret, Route::Transcription] {
        let session = RealtimeExecutor::Session {
            server: Arc::downgrade(state),
            route,
        };
        entries.push((route.call_type().to_owned(), Arc::new(session)));
    }
    entries
}

#[async_trait]
impl GenericCallExecutor for RealtimeExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let chosen = Chosen::try_from(&request.args)?;
        let answer = match self {
            Self::WebRtc { transport, timeout } => {
                webrtc(transport.as_ref(), *timeout, request.args, chosen).await?
            }
            Self::Session { server, route } => {
                let active = server
                    .upgrade()
                    .ok_or_else(|| plain_error("the realtime server has stopped"))?;
                let state = RouteState::new(&active, Arc::new(PassThroughHooks));
                create_session(&state, *route, &request.args, &chosen).await?
            }
        };
        let reply = Reply {
            status: answer.status,
            content_type: answer.content_type,
            body: STANDARD.encode(answer.body),
        };
        Ok(GenericOutcome::Json(converted(reply)?))
    }
}

async fn webrtc(
    transport: &dyn RealtimeCallsDispatch,
    timeout: f64,
    mut fields: RequestMap,
    chosen: Chosen,
) -> Result<UpstreamAnswer, GenericError> {
    let Some(Json::Text(sdp)) = fields.shift_remove("sdp_body") else {
        return Err(GenericError::from(FailureCause::Argument {
            key: "sdp_body".to_owned(),
            expected: "a string",
        }));
    };
    let routed = RoutedCalls {
        litellm_model: chosen.litellm_model,
        api_base: chosen.api_base,
        api_key: chosen.api_key,
        api_version: chosen.api_version,
        timeout_seconds: chosen.timeout_seconds.unwrap_or(timeout),
        extra_headers: None,
    };
    let data = RealtimeCallsData {
        fields,
        sdp_body: Bytes::from(sdp),
    };
    transport
        .exchange(RealtimeCallsExchange {
            data: &data,
            routed: &routed,
        })
        .await
        .map_err(provider_failure)
}

async fn create_session(
    state: &RouteState,
    route: Route,
    data: &RequestMap,
    chosen: &Chosen,
) -> Result<UpstreamAnswer, GenericError> {
    let operation = match route {
        Route::ClientSecret => Operation::ClientSecret {
            session: data.get("session"),
            expires_after: data.get("expires_after"),
        },
        Route::Transcription => Operation::Transcription {
            transcription_session: data.get("transcription_session"),
        },
    };
    let upstream = Box::pin(send(state, data, chosen, route.call_type(), operation))
        .await
        .map_err(|raised| {
            let info = raised.failure_info();
            provider_failure(RealtimeFailure {
                message: info.message,
                status: info.status,
                error_type: None,
                param: None,
            })
        })?;
    Ok(UpstreamAnswer {
        status: upstream.status,
        content_type: None,
        body: Bytes::from(upstream.body),
    })
}

// Keep the provider status on the exception so the router can decide whether to retry.
fn provider_failure(failure: RealtimeFailure) -> GenericError {
    let context = ErrorContext {
        message: failure.message,
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: failure.error_type,
        body_param: failure.param,
        body_code: None,
    };
    GenericError::from(ErrorClass::Api(Box::new(ApiDetails {
        status: failure.status.unwrap_or(500),
        context,
    })))
}
