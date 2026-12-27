use std::collections::BTreeSet;
use std::time::Duration;

use betterlite_core::api::realtime_http_calls::RealtimeHttpCalls;
use betterlite_core::api::realtime_http_calls::call::{
    CallCommon, ClientSecretCall, TranscriptionSessionCall,
};
use betterlite_core::api::realtime_http_calls::error::RealtimeHttpCallsError;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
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
use betterlite_provider::api::realtime_http_transport::error::RealtimeHttpError;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::SecretString;
use uuid::Uuid;

use crate::routing::simple_shuffle::pick_deployment;

use super::dispatch::{DispatchFailure, ServerDispatch};
use super::errors::Raised;
use super::hooks::JsonObject;
use super::state::RouteState;

pub(crate) struct Chosen {
    pub(crate) litellm_model: String,
    pub(crate) api_base: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) api_version: Option<String>,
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
) -> Result<UpstreamResponse, Raised> {
    let mut logging = logging_state(state, &chosen.litellm_model, call_type, data)?;
    let dispatch = ServerDispatch {
        state: &state.server,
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
        extra_headers: None,
        client: None,
        kwargs: data,
    };
    send_operation(&calls, common, operation, &mut logging).await
}

async fn send_operation(
    calls: &RealtimeHttpCalls<'_, ServerDispatch<'_>>,
    common: CallCommon<'_>,
    operation: Operation<'_>,
    logging: &mut LoggingState,
) -> Result<UpstreamResponse, Raised> {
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
    .map_err(call_raised)
}

pub(crate) fn choose(state: &RouteState, model: &str, route_type: &str) -> Result<Chosen, Raised> {
    let deployment = pick_deployment(&state.server.executor, model).map_err(|_error| {
        let missing = ProxyModelNotFoundError::new(
            route_endpoint(route_type).unwrap_or(route_type),
            model,
            true,
        );
        Raised::Other {
            message: missing.detail.error,
            status: Some(400_u16),
        }
    })?;
    let entry = state.server.config.model_list.iter().find(|found| {
        found.model_name == deployment.model_group
            && found.litellm_params.model.as_deref().unwrap_or_default() == deployment.litellm_model
    });
    Ok(Chosen {
        litellm_model: deployment.litellm_model.clone(),
        api_base: Some(deployment.api_base.clone()).filter(|base| !base.is_empty()),
        api_key: deployment.api_key.clone(),
        api_version: entry.and_then(|found| found.litellm_params.api_version.clone()),
        timeout_seconds: entry.and_then(|found| found.litellm_params.timeout),
    })
}

// The router's session rewrite: only a session that already names a model takes the deployment's
pub(crate) fn forwarded_session(data: &JsonObject, chosen: &Chosen) -> Option<Json> {
    match data.get("session") {
        Some(Json::Object(fields)) => {
            let mut forwarded = fields.clone();
            if forwarded.contains_key("model") {
                forwarded.insert(
                    String::from("model"),
                    Json::Text(chosen.litellm_model.clone()),
                );
            }
            Some(Json::Object(forwarded))
        }
        Some(
            value @ (Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)),
        ) => Some(value.clone()),
        None => None,
    }
}

fn logging_state(
    state: &RouteState,
    model: &str,
    call_type: &str,
    data: &JsonObject,
) -> Result<LoggingState, Raised> {
    let init = logging_init(model, call_type, data);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let next_trace_id = || (state.server.executor.next_id)().to_string();
    LoggingState::new(
        init,
        setup,
        &state.server.executor.redactor,
        next_trace_id,
        || Duration::ZERO,
    )
    .map_err(|error| Raised::internal(&error))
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

fn call_raised(error: RealtimeHttpCallsError<DispatchFailure>) -> Raised {
    match error {
        RealtimeHttpCallsError::Resolution(source) => Raised::Other {
            message: source.to_string(),
            status: Some(400_u16),
        },
        RealtimeHttpCallsError::Record(source) => Raised::internal(&source),
        RealtimeHttpCallsError::Logging(source) => Raised::internal(&source),
        RealtimeHttpCallsError::Secret(source) => Raised::internal(&source),
        RealtimeHttpCallsError::Timeout { seconds } => Raised::Other {
            message: format!("the timeout of {seconds} seconds is not a duration"),
            status: None,
        },
        RealtimeHttpCallsError::Dispatch(source) => dispatch_raised(source),
    }
}

fn dispatch_raised(failure: DispatchFailure) -> Raised {
    match failure {
        DispatchFailure::Calls => Raised::Other {
            message: String::from("the realtime calls endpoint is not served by this route"),
            status: Some(400_u16),
        },
        DispatchFailure::Http(error) => http_raised(error),
    }
}

// str(e) and error_status_code's status for every way the provider exchange can fail
fn http_raised(error: RealtimeHttpError) -> Raised {
    match error {
        RealtimeHttpError::Provider(provider) => {
            Raised::from((provider.message, provider.status_code))
        }
        RealtimeHttpError::Status(status) => Raised::from((status.message, status.status_code)),
        RealtimeHttpError::Timeout(timeout) => Raised::from((timeout.message, 408_u16)),
        RealtimeHttpError::Transport(transport) => Raised::from(transport.to_string()),
        RealtimeHttpError::Client(source) => Raised::internal(&source),
        RealtimeHttpError::Logging(source) => Raised::internal(&source),
        RealtimeHttpError::Sdp(source) => Raised::internal(&source),
        RealtimeHttpError::Config(source) => Raised::internal(&source),
        RealtimeHttpError::RequestUrl { url, source } => {
            Raised::from(format!("the request URL {url} is not a URL: {source}"))
        }
        RealtimeHttpError::HeaderName { name, source } => Raised::from(format!(
            "the {name} header name is not a header name: {source}"
        )),
        RealtimeHttpError::HeaderValue { name, source } => Raised::from(format!(
            "the {name} header value is not a header value: {source}"
        )),
        RealtimeHttpError::HeaderNotText { name } => {
            Raised::from(format!("the {name} header value is not text"))
        }
        RealtimeHttpError::Encode(source) => Raised::internal(&source),
    }
}
