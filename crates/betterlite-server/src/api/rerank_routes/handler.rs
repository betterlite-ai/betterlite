use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use indexmap::IndexMap;

use crate::api::request_intake::IntakeCaller;
use crate::api::vector_file_routes::failure::exception_response;
use crate::app::inference::user_router::take_user_config;
use crate::failure_hook::ports::RequestStatus;
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::steps::{GATED_MOCK_PARAM_NAMES, mock_params_disallowed};
use crate::pre_call::rewrites::resolve_call_id;

use super::cached::direct_rerank;
use super::failure::RerankFailure;
use super::success::answered;
use super::{RerankRouteState, decode::decode_rerank_route};

// The failure hook gets the body data the route held when the call failed; boxed to keep the route's Result small
type RouteFailure = Box<(RerankFailure, RequestData)>;

pub(crate) async fn rerank(
    State(state): State<RerankRouteState>,
    caller: IntakeCaller,
    body: Bytes,
) -> Response {
    let call_id = resolve_call_id(
        caller
            .headers
            .get("x-litellm-call-id")
            .and_then(|value| value.to_str().ok()),
    );
    let key = match routed_key(&caller) {
        Ok(key) => key,
        Err(failure) => return exception_response(&failure.to_proxy_exception(&call_id)),
    };
    match execute(&state, &caller, &key, &body, &call_id).await {
        Ok(response) => response,
        Err(failure) => failure_response(&state, &key, &call_id, &failure).await,
    }
}

// The authenticated key B756 resolved; an unauthenticated route test still sees LiteLLM's default record
fn routed_key(caller: &IntakeCaller) -> Result<UserAPIKeyAuth, RerankFailure> {
    if let Some(key) = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.clone())
    {
        return Ok(key);
    }
    default_management_auth(None).map_err(|error| RerankFailure::internal(&error))
}

async fn execute(
    state: &RerankRouteState,
    caller: &IntakeCaller,
    key: &UserAPIKeyAuth,
    body: &[u8],
    call_id: &str,
) -> Result<Response, RouteFailure> {
    let (attached, encoded) = decoded_body(state, body, call_id)?;
    let prepared = state
        .preparation
        .prepare(caller, &encoded)
        .map_err(|failure| Box::new((RerankFailure::from_intake(failure), attached.clone())))?;
    let hook_input = prepared.clone();
    let mut hooked = match state
        .hooks
        .pre_call_hook(key, prepared, CallType::Rerank)
        .await
    {
        Ok(data) => data,
        Err(error) => return Err(Box::new((RerankFailure::from_hook(&error), hook_input))),
    };
    let response = match dispatch(state, key, &mut hooked).await {
        Ok(response) => response,
        Err(failure) => return Err(Box::new((failure, hooked))),
    };
    state
        .hooks
        .update_request_status(call_id, RequestStatus::Success)
        .await;
    Ok(answered(state, key, &hooked, call_id, response))
}

async fn dispatch(
    state: &RerankRouteState,
    key: &UserAPIKeyAuth,
    data: &mut RequestData,
) -> Result<RerankResponse, RerankFailure> {
    // The mock gate reads only names, so keep credentials and the router document out of its input.
    let keys = GATED_MOCK_PARAM_NAMES
        .into_iter()
        .filter(|name| data.contains_key(*name))
        .map(|name| (name.to_owned(), JsonValue::Null))
        .collect();
    mock_params_disallowed(&keys, state.mock_allowed).map_err(|error| {
        let detail = BTreeMap::from([("error", error.to_string())]);
        RerankFailure::http_detail(400, &detail)
    })?;
    data.shift_remove("enable_tag_filtering");
    let user = match take_user_config(data) {
        Some(config) => Some(state.user_router.for_config(config).await?),
        None => None,
    };
    let args = rerank_args(data).map_err(|error| RerankFailure::internal(&error))?;
    if let Some(port) = user {
        return port
            .arerank(args, key)
            .await
            .map_err(RerankFailure::from_exception);
    }
    match &state.router {
        Some(router) => router.route(args, auth_is_proxy_admin(key)).await,
        None => direct_rerank(state.cache.as_ref(), state.sdk.as_ref(), args, &*data)
            .await
            .map_err(RerankFailure::from_exception),
    }
}

// The decoded body with the trusted call id on top, and the data a later failure reports
fn decoded_body(
    state: &RerankRouteState,
    body: &[u8],
    call_id: &str,
) -> Result<(RequestData, Vec<u8>), RouteFailure> {
    let mut initial = RequestData::new();
    initial.insert(
        String::from("litellm_call_id"),
        Json::Text(call_id.to_owned()),
    );
    let decoded = decode_rerank_route(body, state.limits)
        .map_err(|error| Box::new((RerankFailure::from_decode(error), initial.clone())))?;
    let mut attached = decoded;
    // the trusted call id wins over a client-supplied one, as `data = orjson.loads(body) | data` does
    attached.insert(
        String::from("litellm_call_id"),
        Json::Text(call_id.to_owned()),
    );
    let encoded = serde_json::to_vec(&attached)
        .map_err(|error| Box::new((RerankFailure::internal(&error), attached.clone())))?;
    Ok((attached, encoded))
}

async fn failure_response(
    state: &RerankRouteState,
    key: &UserAPIKeyAuth,
    call_id: &str,
    held: &(RerankFailure, RequestData),
) -> Response {
    let (failure, data) = held;
    // the route ignores the hook's return value, as LiteLLM's except block does
    let _transformed = state.hooks.post_call_failure_hook(key, data, failure).await;
    tracing::error!("{}", failure.message);
    exception_response(&failure.to_proxy_exception(call_id))
}

// The eight positional arguments litellm.arerank declares; every other data key lands in kwargs
#[derive(serde::Deserialize)]
struct WireArgs {
    model: String,
    query: String,
    documents: Vec<RerankDocument>,
    #[serde(default)]
    custom_llm_provider: Option<String>,
    #[serde(default)]
    top_n: Option<i64>,
    #[serde(default)]
    rank_fields: Option<Vec<String>>,
    #[serde(default)]
    return_documents: Option<bool>,
    #[serde(default)]
    max_chunks_per_doc: Option<i64>,
    #[serde(flatten)]
    kwargs: IndexMap<String, Json>,
}

// getattr(litellm, "arerank")(**data): named arguments first, the rest preserved as kwargs
pub(crate) fn rerank_args(data: &RequestData) -> Result<AsyncRerankArgs, serde_json::Error> {
    let encoded = serde_json::to_value(data)?;
    let wire: WireArgs = serde_json::from_value(encoded)?;
    Ok(AsyncRerankArgs {
        model: wire.model,
        query: wire.query,
        documents: wire.documents,
        custom_llm_provider: wire.custom_llm_provider,
        top_n: wire.top_n,
        rank_fields: wire.rank_fields,
        return_documents: wire.return_documents,
        max_chunks_per_doc: wire.max_chunks_per_doc,
        kwargs: wire.kwargs,
    })
}
