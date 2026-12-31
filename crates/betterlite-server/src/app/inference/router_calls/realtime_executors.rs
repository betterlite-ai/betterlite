pub(crate) mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_error::error::details::{ApiDetails, RateLimitDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use super::{CallExecutors, load_credentials};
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

enum Endpoint {
    WebRtc {
        transport: Arc<dyn RealtimeCallsDispatch>,
        timeout: f64,
    },
    Session(Route),
}

struct RealtimeExecutor {
    endpoint: Endpoint,
    server: Weak<ServerState>,
}

pub(super) fn realtime_executors(state: &Arc<ServerState>) -> CallExecutors {
    let (transport, timeout) = state.realtime_transport();
    let endpoints = [
        (CALLS, Endpoint::WebRtc { transport, timeout }),
        (
            Route::ClientSecret.call_type(),
            Endpoint::Session(Route::ClientSecret),
        ),
        (
            Route::Transcription.call_type(),
            Endpoint::Session(Route::Transcription),
        ),
    ];
    let mut entries = Vec::new();
    for (name, endpoint) in endpoints {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(RealtimeExecutor {
            endpoint,
            server: Arc::downgrade(state),
        });
        entries.push((name.to_owned(), executor));
    }
    entries
}

#[async_trait]
impl GenericCallExecutor for RealtimeExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let mut args = request.args;
        let active = self
            .server
            .upgrade()
            .ok_or_else(|| plain_error("the realtime server has stopped"))?;
        load_credentials(&active, &mut args);
        let chosen = Chosen::try_from(&args)?;
        let answer = match &self.endpoint {
            Endpoint::WebRtc { transport, timeout } => {
                webrtc(transport.as_ref(), *timeout, args, chosen).await?
            }
            Endpoint::Session(route) => {
                let state = RouteState::new(&active, Arc::new(PassThroughHooks));
                create_session(&state, *route, &args, &chosen).await?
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
        extra_headers: chosen.extra_headers,
    };
    let offer = STANDARD
        .decode(sdp)
        .map_err(|error| plain_error(&error.to_string()))?;
    let data = RealtimeCallsData {
        fields,
        sdp_body: Bytes::from(offer),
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
    if failure.status == Some(429) {
        return GenericError::from(ErrorClass::RateLimit(Box::new(RateLimitDetails {
            context,
            category: RateLimitCategory::VendorRateLimit,
            dimension: None,
            headers: BTreeMap::new(),
        })));
    }
    GenericError::from(ErrorClass::Api(Box::new(ApiDetails {
        status: failure.status.unwrap_or(500),
        context,
    })))
}
