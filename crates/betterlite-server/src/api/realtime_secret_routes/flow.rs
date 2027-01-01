use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use betterlite_core::api::realtime_contracts::decode::{
    RealtimeContract, RealtimeContractKind, decode_realtime_contract,
};
use betterlite_core::api::realtime_contracts::records::RealtimeClientSecretRequest;
use betterlite_core::api::realtime_ephemeral_ids::prepare::{
    PrepareError, PreparedSession, prepare_client_secret_session,
};
use betterlite_core::api::realtime_ephemeral_ids::session::{
    DEFAULT_TRANSCRIPTION_MODEL, RealtimeSessionType,
};
use betterlite_models::decisions::Json;
use futures_util::FutureExt as _;
use indexmap::IndexMap;

use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
use crate::app::inference::router_routing::realtime;
use crate::app::pass_through::configured::answers::exception_response;
use crate::auth::auth_identity::AuthContext;
use crate::auth::entity_model_access::EntityModelRule;

use super::client_secret;
use super::errors::{Raised, Route};
use super::grants::RouteGrants;
use super::hooks::{FailureCall, JsonObject, PreCallCall};
use super::response::{self, UpstreamAnswer};
use super::state::RouteState;
use super::transcription;
use super::wire;

#[derive(Clone, Copy)]
struct Attempt<'call> {
    route: Route,
    state: &'call RouteState,
    caller: &'call IntakeCaller,
    auth: &'call AuthContext,
}

pub(crate) async fn secret_route(
    State(state): State<Arc<RouteState>>,
    caller: IntakeCaller,
    mut request: Request,
) -> Response {
    let Some(auth) = request.extensions().get::<AuthContext>().cloned() else {
        return missing_key_response();
    };
    let route = if request.uri().path().ends_with("/transcription_sessions") {
        Route::Transcription
    } else {
        Route::ClientSecret
    };
    let mut data = IndexMap::new();
    let call = Attempt {
        route,
        state: &state,
        caller: &caller,
        auth: &auth,
    };
    // Prove Send while the request borrows have concrete lifetimes.
    let result = attempt(call, &mut request, &mut data).boxed().await;
    finish(result, call, &data).boxed().await
}

// The handler's try/except: a failure runs the failure hook and answers, a success wraps the provider answer
async fn finish(
    result: Result<UpstreamAnswer, Raised>,
    call: Attempt<'_>,
    data: &JsonObject,
) -> Response {
    match result {
        Ok(upstream) => response::answer(call.state, call.auth, upstream, call.route),
        Err(raised) => {
            let failure = raised.failure_info();
            let key = call.auth.principal.source_key.0.as_ref();
            if call
                .state
                .hooks
                .post_call_failure_hook(FailureCall {
                    key,
                    data,
                    exception: &failure,
                })
                .await
                .is_err()
            {
                return super::errors::internal_answer();
            }
            exception_response(&raised.into_proxy(call.route))
        }
    }
}

async fn attempt(
    call: Attempt<'_>,
    request: &mut Request,
    data: &mut JsonObject,
) -> Result<UpstreamAnswer, Raised> {
    let rule = request.extensions().get::<Arc<EntityModelRule>>().cloned();
    let body = super::body::read_json(&call.state.request_body, request).await?;
    let (model, session_type) = match call.route {
        Route::ClientSecret => {
            let contract = decoded(&body, RealtimeContractKind::ClientSecretRequest)?;
            let RealtimeContract::ClientSecretRequest(record) = contract else {
                return Err(super::errors::shape_error());
            };
            let prepared = prepare(call, rule.as_deref(), &record).boxed().await?;
            *data = client_secret::data(&record, &prepared);
            (prepared.model, prepared.session_type)
        }
        Route::Transcription => {
            let contract = decoded(&body, RealtimeContractKind::TranscriptionRequest)?;
            let RealtimeContract::TranscriptionRequest(record) = contract else {
                return Err(super::errors::shape_error());
            };
            let model = record
                .resolved_model()
                .filter(|model| !model.is_empty())
                .unwrap_or(DEFAULT_TRANSCRIPTION_MODEL)
                .to_owned();
            let grants = RouteGrants {
                rule: rule.as_deref(),
                token: call.auth.principal.source_key.0.as_ref(),
                max_recurse_depth: call.state.max_recurse_depth,
            };
            let authorized = grants.authorize_model(&model).boxed();
            authorized.await.map_err(Raised::Proxy)?;
            *data = transcription::data(&body, &model);
            (model, RealtimeSessionType::Transcription)
        }
    };
    exchange(call, data, model, session_type).boxed().await
}

// B1103's enrichment, the pre-call hook, route_request, then the answer's identity
async fn exchange(
    call: Attempt<'_>,
    data: &mut JsonObject,
    model: String,
    session_type: RealtimeSessionType,
) -> Result<UpstreamAnswer, Raised> {
    let call_type = call.route.call_type();
    *data = enrich(call.state, call.caller, data)?;
    *data = pre_call(call.state, call.auth, data, call_type)
        .boxed()
        .await?;
    wire::routing_model(data)?;
    let key = call.auth.principal.source_key.0.as_ref();
    let upstream = realtime::send(&call.state.server, call_type, data, key)
        .boxed()
        .await
        .map_err(Raised::Proxy)?;
    Ok(UpstreamAnswer {
        status: upstream.status,
        body: upstream.body.to_vec(),
        model,
        session_type,
    })
}

fn decoded(body: &JsonObject, kind: RealtimeContractKind) -> Result<RealtimeContract, Raised> {
    let encoded = serde_json::to_vec(&Json::Object(body.clone()))
        .map_err(|error| Raised::internal(&error))?;
    decode_realtime_contract(&encoded, kind, wire::DECODE_LIMITS)
        .map_err(|error| Raised::internal(&error))
}

async fn prepare(
    call: Attempt<'_>,
    rule: Option<&EntityModelRule>,
    record: &RealtimeClientSecretRequest,
) -> Result<PreparedSession, Raised> {
    let grants = RouteGrants {
        rule,
        token: call.auth.principal.source_key.0.as_ref(),
        max_recurse_depth: call.state.max_recurse_depth,
    };
    prepare_client_secret_session(record, &call.auth.principal, None, None::<&()>, &grants)
        .boxed()
        .await
        .map_err(|error| match error {
            PrepareError::Grant(exception) => Raised::Proxy(exception),
            PrepareError::Encode(source) => Raised::internal(&source),
        })
}

// B1103's enrichment over the chat intake callable, as every proxy route reaches it
fn enrich(
    state: &RouteState,
    caller: &IntakeCaller,
    data: &JsonObject,
) -> Result<JsonObject, Raised> {
    let bytes = serde_json::to_vec(&Json::Object(data.clone()))
        .map_err(|error| Raised::internal(&error))?;
    let outcome =
        request_setup::prepare(&state.server, caller, &bytes).map_err(wire::intake_raised)?;
    Ok(outcome.data)
}

async fn pre_call(
    state: &RouteState,
    auth: &AuthContext,
    data: &JsonObject,
    call_type: &str,
) -> Result<JsonObject, Raised> {
    state
        .hooks
        .pre_call_hook(PreCallCall {
            key: auth.principal.source_key.0.as_ref(),
            data,
            call_type,
        })
        .await
        .map_err(Raised::hook)
}
