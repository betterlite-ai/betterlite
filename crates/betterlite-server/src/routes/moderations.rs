use std::mem;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::operation::moderation::ModerationFailure;
use betterlite_models::call_helpers::response_metadata::{
    RESPONSE_MS, ResponseStamp, TimingMetrics, stamp_response_metadata,
};
use betterlite_models::decisions::{HiddenParams, Json as HiddenJson};
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::FutureExt as _;

use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup::{RoutePreparation, ServerPreparation};
use crate::api::rerank_routes::success::object_of;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::handler_hooks::moderation::ModerationHooks;
use crate::app::inference::router_calls::responses_read_executors::route::route_request;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::outcome::MessagesOutcome;
use crate::pre_call::rewrites::resolve_call_id;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

use self::hooks::{Call, Failure};
use self::render::{refusal, render_failure, routed_failure};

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
        Self {
            server: Arc::clone(state),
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
    server: Arc<ServerState>,
    preparation: Arc<dyn RoutePreparation>,
    hooks: Arc<dyn ModerationHooks>,
    defaults: ModelDefaults,
    include_call_id: bool,
    detailed_timing: DetailedTiming,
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
    match serve(&state, &caller, &mut call, &body).boxed().await {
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
    if request.model.is_none() {
        return Err(Failure::Call(refusal()));
    }
    let route_type = <&'static str>::from(RouteType::Moderation);
    let admin = auth_is_proxy_admin(call.key);
    let outcome = route_request(&state.server, route_type, call.data.clone(), admin)
        .boxed()
        .await
        .map_err(|error| Failure::Call(routed_failure(&error)))?;
    state.hooks.record_success(call.id);
    answered(state, outcome, call)
}

// proxy_server.py's moderation handler reads model_id and api_base off the response's _hidden_params for get_custom_headers
fn answered(
    state: &ModerationState,
    outcome: MessagesOutcome,
    call: &mut Call<'_>,
) -> Result<Response, Failure> {
    let MessagesOutcome::Message { body, hidden } = outcome else {
        return Err(Failure::Call(ModerationFailure::plain(
            500,
            Some("internal_server_error"),
            "the moderation call answered a stream",
        )));
    };
    let model_id = hidden
        .get("model_id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let api_base = hidden
        .get("api_base")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let stamped = response_metadata(
        Served {
            model_id,
            api_base,
            model_name: hidden.get("litellm_model_name").and_then(JsonValue::as_str),
        },
        call,
    );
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
        model_id: Some(model_id.to_owned()),
        cache_key: None,
        api_base: Some(api_base.to_owned()),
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
    Ok((headers, Json(body)).into_response())
}

// the served deployment as the response's _hidden_params name it
struct Served<'hidden> {
    model_id: &'hidden str,
    api_base: &'hidden str,
    model_name: Option<&'hidden str>,
}

fn response_metadata(served: Served<'_>, call: &Call<'_>) -> HiddenParams {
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
        api_base: Some(HiddenJson::Text(served.api_base.to_owned())),
        model_id: Some(HiddenJson::Text(served.model_id.to_owned())),
        // the handler reads no cost back and passes none to get_custom_headers
        response_cost: HiddenJson::Null,
        additional_headers: None,
        model_name: served.model_name,
    };
    let mut stamped = HiddenParams::new();
    stamp_response_metadata(&mut stamped, stamp);
    stamped
}
