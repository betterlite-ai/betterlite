use std::mem;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext as DispatchContext, CallInputs};
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::CallResult;
use betterlite_core::operation::Operation;
use betterlite_core::operation::moderation::{
    ModerationCall, ModerationCallInput, ModerationFailure, ModerationRequest as DispatchRequest,
    ModerationResult, route_error,
};
use betterlite_models::call_helpers::response_metadata::{
    RESPONSE_MS, ResponseStamp, TimingMetrics, stamp_response_metadata,
};
use betterlite_models::decisions::{HiddenParams, Json as HiddenJson};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::moderation_execution::send;
use betterlite_openai::moderation_request::ModerationRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use uuid::Uuid;

use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup::{RoutePreparation, ServerPreparation};
use crate::api::rerank_routes::success::object_of;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::handler_hooks::moderation::ModerationHooks;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::rewrites::resolve_call_id;
use crate::routing::router_weights;
use crate::state::ServerState;

use self::hooks::{Call, Failure};
use self::render::{dispatch_failure, refusal, render_failure};

mod hooks;
mod render;
mod tests;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let mut router = Router::new();
    router = router.route("/moderations", post(moderations));
    router = router.route("/v1/moderations", post(moderations));
    router.with_state(ModerationState::from(state))
}

impl From<&Arc<ServerState>> for ModerationState {
    fn from(state: &Arc<ServerState>) -> Self {
        let executor = &state.executor;
        let dispatch = Arc::new(Dispatch::new(
            executor.deployments.clone(),
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        ));
        Self {
            calls: Arc::new(ModerationCalls {
                executor: Arc::clone(executor),
            }),
            dispatch,
            preparation: Arc::new(ServerPreparation {
                server: Arc::clone(state),
            }),
            hooks: HandlerHooks::from_server(state),
            defaults: ModelDefaults::from(&state.config.sections.moderation_model),
            include_call_id: state
                .config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
            detailed_timing: state.config.sections.detailed_timing,
        }
    }
}

#[derive(Clone)]
struct ModerationState {
    calls: Arc<ModerationCalls>,
    dispatch: Arc<Dispatch>,
    preparation: Arc<dyn RoutePreparation>,
    hooks: Arc<dyn ModerationHooks>,
    defaults: ModelDefaults,
    include_call_id: bool,
    detailed_timing: DetailedTiming,
}

// the OpenAI moderation call sits behind the dispatch port, so the route keeps no provider code
struct ModerationCalls {
    executor: Arc<ChatExecutor>,
}

#[async_trait]
impl ModerationCall for ModerationCalls {
    async fn moderate(
        &self,
        call: ModerationCallInput<'_>,
    ) -> Result<ModerationResult, ModerationFailure> {
        send(&self.executor, &call.deployment, call.request)
            .await
            .map(|outcome| ModerationResult {
                response: outcome.response,
                upstream_headers: outcome.upstream.headers,
                upstream_time: outcome.upstream_time,
            })
            .map_err(|error| route_error(&error, &self.executor.redactor))
    }
}

async fn moderations(
    State(state): State<ModerationState>,
    caller: IntakeCaller,
    body: Bytes,
) -> Response {
    let started = Instant::now();
    let call_id = resolve_call_id(
        caller
            .headers
            .get("x-litellm-call-id")
            .and_then(|value| value.to_str().ok()),
    );
    let source = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref());
    let key = match default_management_auth(source) {
        Ok(key) => key,
        Err(error) => {
            let failure =
                ModerationFailure::plain(500, Some("internal_server_error"), &error.to_string());
            return render_failure(Failure::Call(failure), &call_id, state.include_call_id);
        }
    };
    let mut data = JsonMap::new();
    data.insert(
        String::from("litellm_call_id"),
        JsonValue::String(call_id.clone()),
    );
    let mut call = Call {
        id: &call_id,
        key: &key,
        started,
        data,
    };
    let serving: BoxFuture<'_, Result<Response, Failure>> =
        Box::pin(serve(&state, &caller, &mut call, &body));
    match serving.await {
        Ok(response) => response,
        Err(failure) => {
            state.hooks.report_failure(&key, &call.data, &failure).await;
            render_failure(failure, &call_id, state.include_call_id)
        }
    }
}

async fn serve(
    state: &ModerationState,
    caller: &IntakeCaller,
    call: &mut Call<'_>,
    body: &[u8],
) -> Result<Response, Failure> {
    let request = call.prepare(state, caller, body).await?;
    let model = request
        .model
        .as_deref()
        .ok_or_else(|| Failure::Call(refusal(None)))?;
    let scope = router_weights::scope(caller, Some(model)).await;
    let deployment = scope
        .pick(&state.calls.executor)
        .map_err(|_error| Failure::Call(refusal(Some(model))))?;
    let dispatch: BoxFuture<'_, Result<ModerationResult, ModerationFailure>> =
        Box::pin(execute(state, request, deployment, call.id));
    let result = dispatch.await.map_err(Failure::Call)?;
    state.hooks.record_success(call.id);
    answered(state, deployment, result, call)
}

async fn execute(
    state: &ModerationState,
    request: ModerationRequest,
    deployment: &ChatDeployment,
    call_id: &str,
) -> Result<ModerationResult, ModerationFailure> {
    let held: Arc<ModerationCalls> = Arc::clone(&state.calls);
    let calls: Arc<dyn ModerationCall> = held;
    let operation = Operation::Moderation(DispatchRequest {
        call_id: call_id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        dispatch: Arc::clone(&state.dispatch),
        calls,
    });
    let context = DispatchContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    let redactor = &state.calls.executor.redactor;
    let result = state
        .dispatch
        .execute(operation, &context)
        .await
        .map_err(|error| dispatch_failure(error, redactor))?;
    let CallResult::Moderation(answer) = result else {
        return Err(dispatch_failure(
            DispatchError::NotBuilt {
                entry: "moderation",
            },
            redactor,
        ));
    };
    Ok(answer)
}

// proxy_server.py's moderation handler gives get_custom_headers the served model id, api base and the response's hidden params, but no cache key or logging object
fn answered(
    state: &ModerationState,
    deployment: &ChatDeployment,
    result: ModerationResult,
    call: &mut Call<'_>,
) -> Result<Response, Failure> {
    let stamped = response_metadata(deployment, call);
    let key = KeyHeaderView::from_key(call.key).map_err(|error| {
        Failure::Call(ModerationFailure::plain(
            500,
            Some("internal_server_error"),
            &error.to_string(),
        ))
    })?;
    let input = CustomHeadersInput {
        model_region: key.allowed_model_region.clone(),
        key,
        call_id: Some(call.id.to_owned()),
        model_id: Some(deployment.model_id.clone()),
        cache_key: None,
        api_base: Some(deployment.api_base.clone()),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        response_cost: None,
        hidden_params: object_of(&stamped),
        fastest_batch: None,
        request_data: mem::take(&mut call.data),
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: Vec::new(),
    };
    let headers = custom_headers(&input, state.detailed_timing);
    Ok((headers, Json(result.response)).into_response())
}

fn response_metadata(deployment: &ChatDeployment, call: &Call<'_>) -> HiddenParams {
    let mut timing = TimingMetrics::new();
    let response_ms = call
        .started
        .elapsed()
        .as_secs_f64()
        .mul_add(1000.0_f64, 0.0_f64);
    timing.insert(RESPONSE_MS.to_owned(), response_ms);
    let stamp = ResponseStamp {
        timing,
        // the logging object's callback_duration_ms, 0.0 because betterlite runs no callbacks
        callback_duration_ms: 0.0_f64,
        phases: None,
        call_id: Some(call.id),
        api_base: Some(HiddenJson::Text(deployment.api_base.clone())),
        model_id: Some(HiddenJson::Text(deployment.model_id.clone())),
        // the handler reads no cost back and passes none to get_custom_headers
        response_cost: HiddenJson::Null,
        additional_headers: None,
        model_name: Some(&deployment.litellm_model),
    };
    let mut stamped = HiddenParams::new();
    stamp_response_metadata(&mut stamped, stamp);
    stamped
}
