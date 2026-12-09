use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use betterlite_core::api::realtime_contracts::decode::{RealtimeContract, RealtimeContractKind};
use betterlite_core::api::realtime_contracts::records::RealtimeClientSecretRequest;
use betterlite_core::api::realtime_ephemeral_ids::prepare::{
    PrepareError, PreparedSession, prepare_client_secret_session,
};
use betterlite_core::api::realtime_ephemeral_ids::session::{
    DEFAULT_TRANSCRIPTION_MODEL, RealtimeSessionType,
};
use betterlite_openai::chat::ChatRequest;
use indexmap::IndexMap;

use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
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

const CLIENT_SECRET_CALL_TYPE: &str = "acreate_realtime_client_secret";
const TRANSCRIPTION_CALL_TYPE: &str = "acreate_realtime_transcription_session";
const EMPTY_CHAT: &[u8] = br#"{"messages":[]}"#;

pub(crate) async fn client_secret_route(
    State(state): State<Arc<RouteState>>,
    caller: IntakeCaller,
    mut request: Request,
) -> Response {
    let Some(auth) = request.extensions().get::<AuthContext>().cloned() else {
        return missing_key_response();
    };
    let mut data = IndexMap::new();
    let result = client_secret_attempt(&state, &caller, &auth, &mut request, &mut data).await;
    finish(result, &state, &auth, &data, Route::ClientSecret).await
}

pub(crate) async fn transcription_route(
    State(state): State<Arc<RouteState>>,
    caller: IntakeCaller,
    mut request: Request,
) -> Response {
    let Some(auth) = request.extensions().get::<AuthContext>().cloned() else {
        return missing_key_response();
    };
    let mut data = IndexMap::new();
    let result = transcription_attempt(&state, &caller, &auth, &mut request, &mut data).await;
    finish(result, &state, &auth, &data, Route::Transcription).await
}

// The handler's try/except: a failure runs the failure hook and answers, a success wraps the provider answer
async fn finish(
    result: Result<UpstreamAnswer, Raised>,
    state: &RouteState,
    auth: &AuthContext,
    data: &JsonObject,
    route: Route,
) -> Response {
    match result {
        Ok(upstream) => match route {
            Route::ClientSecret => response::client_secret(state, auth, upstream),
            Route::Transcription => response::transcription(state, auth, upstream),
        },
        Err(raised) => {
            let failure = raised.failure_info();
            let key = auth.principal.source_key.0.as_ref();
            if state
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
            raised.answer(route)
        }
    }
}

async fn client_secret_attempt(
    state: &RouteState,
    caller: &IntakeCaller,
    auth: &AuthContext,
    request: &mut Request,
    data: &mut JsonObject,
) -> Result<UpstreamAnswer, Raised> {
    let rule = request.extensions().get::<Arc<EntityModelRule>>().cloned();
    let body = super::body::read_json(&state.request_body, request).await?;
    let contract = wire::decoded_request(
        &wire::encode(&body)?,
        RealtimeContractKind::ClientSecretRequest,
    )?;
    let RealtimeContract::ClientSecretRequest(record) = contract else {
        return Err(super::errors::shape_error());
    };
    let prepared = prepare(&record, auth, rule.as_deref(), state.max_recurse_depth).await?;
    *data = client_secret::data(&record, &prepared);
    *data = enrich(state, caller, data)?;
    *data = pre_call(state, auth, data, CLIENT_SECRET_CALL_TYPE).await?;
    let chosen = super::call::choose(state, &wire::routing_model(data)?, CLIENT_SECRET_CALL_TYPE)?;
    let session = super::call::forwarded_session(data, &chosen);
    let expires_after = data.get("expires_after").cloned();
    let upstream = super::call::send(
        state,
        data,
        &chosen,
        CLIENT_SECRET_CALL_TYPE,
        super::call::Operation::ClientSecret {
            session: session.as_ref(),
            expires_after: expires_after.as_ref(),
        },
    )
    .await?;
    Ok(UpstreamAnswer {
        status: upstream.status,
        body: upstream.body,
        model: prepared.model,
        session_type: prepared.session_type,
    })
}

async fn transcription_attempt(
    state: &RouteState,
    caller: &IntakeCaller,
    auth: &AuthContext,
    request: &mut Request,
    data: &mut JsonObject,
) -> Result<UpstreamAnswer, Raised> {
    let rule = request.extensions().get::<Arc<EntityModelRule>>().cloned();
    let body = super::body::read_json(&state.request_body, request).await?;
    let contract = wire::decoded_request(
        &wire::encode(&body)?,
        RealtimeContractKind::TranscriptionRequest,
    )?;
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
        token: auth.principal.source_key.0.as_ref(),
        max_recurse_depth: state.max_recurse_depth,
    };
    grants.authorize_model(&model).await?;
    *data = transcription::data(&body, &model);
    *data = enrich(state, caller, data)?;
    *data = pre_call(state, auth, data, TRANSCRIPTION_CALL_TYPE).await?;
    let chosen = super::call::choose(state, &wire::routing_model(data)?, TRANSCRIPTION_CALL_TYPE)?;
    let upstream = super::call::send(
        state,
        data,
        &chosen,
        TRANSCRIPTION_CALL_TYPE,
        super::call::Operation::Transcription {
            transcription_session: data.get("transcription_session"),
        },
    )
    .await?;
    Ok(UpstreamAnswer {
        status: upstream.status,
        body: upstream.body,
        model,
        session_type: RealtimeSessionType::Transcription,
    })
}

async fn prepare(
    record: &RealtimeClientSecretRequest,
    auth: &AuthContext,
    rule: Option<&EntityModelRule>,
    max_recurse_depth: i64,
) -> Result<PreparedSession, Raised> {
    let grants = RouteGrants {
        rule,
        token: auth.principal.source_key.0.as_ref(),
        max_recurse_depth,
    };
    prepare_client_secret_session(record, &auth.principal, None, None::<&()>, &grants)
        .await
        .map_err(|error| match error {
            PrepareError::Grant(exception) => Raised::proxy(exception),
            PrepareError::Encode(source) => Raised::internal(&source),
        })
}

// B1103's enrichment over the chat intake callable, as every proxy route reaches it
fn enrich(
    state: &RouteState,
    caller: &IntakeCaller,
    data: &JsonObject,
) -> Result<JsonObject, Raised> {
    let bytes = wire::encode(data)?;
    let original = ChatRequest::parse(EMPTY_CHAT).map_err(|error| Raised::internal(&error))?;
    let outcome = request_setup::prepare(&state.server, caller, &original, &bytes)
        .map_err(wire::intake_raised)?;
    Ok(outcome.result.data)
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
