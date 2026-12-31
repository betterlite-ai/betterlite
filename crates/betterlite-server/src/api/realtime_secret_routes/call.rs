use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use betterlite_core::api::realtime_http_calls::RealtimeHttpCalls;
use betterlite_core::api::realtime_http_calls::call::{
    CallCommon, ClientSecretCall, TranscriptionSessionCall,
};
use betterlite_core::api::realtime_http_calls::error::RealtimeHttpCallsError;
use betterlite_env::number;
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_sdk::call_wrapper::error::plain_error;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde_path_to_error::Segment;
use uuid::Uuid;

use crate::api::realtime_routes::RealtimeFailure;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::realtime_executors::AttemptFailure;
use crate::state::ServerState;

use super::dispatch::{DispatchFailure, ServerDispatch};
use super::hooks::JsonObject;
use super::state::RouteState;

#[derive(Deserialize)]
pub(crate) struct Chosen {
    #[serde(rename = "model")]
    pub(crate) litellm_model: String,
    pub(crate) api_base: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) api_version: Option<String>,
    #[serde(skip)]
    pub(crate) num_retries: Option<u32>,
    pub(crate) extra_headers: Option<BTreeMap<String, String>>,
    #[serde(rename = "timeout")]
    pub(crate) timeout_seconds: Option<f64>,
}

pub(crate) enum Operation<'call> {
    ClientSecret {
        session: Option<&'call Json>,
        expires_after: Option<&'call Json>,
    },
    Transcription {
        transcription_session: Option<&'call Json>,
    },
}

pub(crate) async fn send(
    state: &RouteState,
    data: &JsonObject,
    chosen: &Chosen,
    call_type: &str,
    operation: Operation<'_>,
) -> Result<UpstreamResponse, AttemptFailure> {
    let mut logging = logging_state(&state.server, &chosen.litellm_model, call_type, data)?;
    let dispatch = ServerDispatch {
        state: &state.server,
        header_order: header_order(data),
    };
    let custom_providers: BTreeSet<String> = BTreeSet::new();
    let snapshot = state.server.shared.model_cost.load();
    let resolution = ResolutionContext {
        catalog: snapshot.catalog.as_ref(),
        known_model_names: &state.known_models,
        custom_providers: &custom_providers,
        environment: &state.server.shared.environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials {
            api_key: state.http.api_key.clone(),
            api_base: state.http.api_base.clone(),
            xai_key: None,
            inception_key: None,
            lemonade_key: None,
        },
    };
    let calls = RealtimeHttpCalls {
        dispatch: &dispatch,
        settings: &state.http,
        secrets: &state.server.shared.live_secrets,
        resolution,
    };
    let common = CallCommon {
        model: Some(&chosen.litellm_model),
        timeout: chosen.timeout_seconds,
        api_base: chosen.api_base.as_deref(),
        api_key: chosen.api_key.as_ref(),
        api_version: chosen.api_version.as_deref(),
        extra_headers: chosen.extra_headers.as_ref(),
        client: None,
        kwargs: data,
    };
    send_operation(&calls, common, operation, &mut logging).await
}

// Chosen validates the SDK's header map, but only the original arguments retain insertion order.
pub(crate) fn header_order(data: &JsonObject) -> Vec<&str> {
    let Some(Json::Object(headers)) = data.get("extra_headers") else {
        return Vec::new();
    };
    headers.keys().map(String::as_str).collect()
}

async fn send_operation(
    calls: &RealtimeHttpCalls<'_, ServerDispatch<'_>>,
    common: CallCommon<'_>,
    operation: Operation<'_>,
    logging: &mut LoggingState,
) -> Result<UpstreamResponse, AttemptFailure> {
    match operation {
        Operation::ClientSecret {
            session,
            expires_after,
        } => {
            calls
                .acreate_realtime_client_secret(
                    ClientSecretCall {
                        common,
                        session,
                        expires_after,
                    },
                    logging,
                )
                .await
        }
        Operation::Transcription {
            transcription_session,
        } => {
            calls
                .acreate_realtime_transcription_session(
                    TranscriptionSessionCall {
                        common,
                        transcription_session,
                    },
                    logging,
                )
                .await
        }
    }
    .map_err(call_failure)
}

impl TryFrom<&JsonObject> for Chosen {
    type Error = ErrorClass;

    fn try_from(data: &JsonObject) -> Result<Self, Self::Error> {
        let fields = serde_json::to_value(data).map_err(|error| plain_error(&error.to_string()))?;
        let mut chosen: Self = serde_path_to_error::deserialize(fields).map_err(|error| {
            // Nested keys and malformed values can contain credentials.
            if let Some(Segment::Map { key }) = error.path().iter().next() {
                plain_error(&format!("invalid realtime deployment field {key}"))
            } else {
                plain_error(&error.inner().to_string())
            }
        })?;
        chosen.api_base = chosen.api_base.filter(|base| !base.is_empty());
        chosen.num_retries = match data.get("num_retries") {
            None | Some(Json::Null) => None,
            Some(Json::Text(raw)) => {
                number("num_retries", raw).map_err(|error| plain_error(&error.to_string()))?
            }
            Some(value) => Some(
                converted(value)
                    .map_err(|_error| plain_error("num_retries must be a nonnegative integer"))?,
            ),
        };
        Ok(chosen)
    }
}

pub(crate) fn logging_state(
    state: &ServerState,
    model: &str,
    call_type: &str,
    data: &JsonObject,
) -> Result<LoggingState, RealtimeFailure> {
    let init = logging_init(model, call_type, data);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let next_trace_id = || (state.executor.next_id)().to_string();
    LoggingState::new(init, setup, &state.executor.redactor, next_trace_id, || {
        Duration::ZERO
    })
    .map_err(|error| RealtimeFailure::internal(error.to_string()))
}

fn logging_init(model: &str, call_type: &str, data: &JsonObject) -> LoggingInit {
    LoggingInit {
        model: model.to_owned(),
        call_type: call_type.to_owned(),
        start_time: Utc::now().fixed_offset(),
        litellm_call_id: Uuid::new_v4().to_string(),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: data.clone(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

fn call_failure(error: RealtimeHttpCallsError<DispatchFailure>) -> AttemptFailure {
    match error {
        RealtimeHttpCallsError::Dispatch(DispatchFailure::Http(source)) => {
            AttemptFailure::Http(RealtimeHttpCallsError::Dispatch(source))
        }
        RealtimeHttpCallsError::Resolution(source) => {
            AttemptFailure::Http(RealtimeHttpCallsError::Resolution(source))
        }
        RealtimeHttpCallsError::Dispatch(DispatchFailure::Calls) => {
            AttemptFailure::from(RealtimeFailure::http(400, error.to_string()))
        }
        RealtimeHttpCallsError::Record(_)
        | RealtimeHttpCallsError::Logging(_)
        | RealtimeHttpCallsError::Secret(_)
        | RealtimeHttpCallsError::Timeout { .. } => {
            AttemptFailure::from(RealtimeFailure::internal(error.to_string()))
        }
    }
}
