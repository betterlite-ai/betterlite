use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_poll_state::access::{PollAccess, PollCaller};
use betterlite_core::api::responses_poll_state::is_polling_id;
use betterlite_core::api::responses_read_routes::polling::{
    PollingRouteError, cancel_polled, delete_polled, get_polled,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::responses_read_routes::error::{internal, missing_key_response, poll_denial};
use crate::api::responses_read_routes::processor::ProviderOperation;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::route_type::RouteType;

mod provider;

pub(crate) fn router(state: Arc<ResponsesReadState>) -> Router {
    Router::new()
        .route(
            "/v1/responses/{response_id}",
            get(get_response).delete(delete_response),
        )
        .route(
            "/responses/{response_id}",
            get(get_response).delete(delete_response),
        )
        .route(
            "/openai/v1/responses/{response_id}",
            get(get_response).delete(delete_response),
        )
        .route("/v1/responses/{response_id}/input_items", get(input_items))
        .route("/responses/{response_id}/input_items", get(input_items))
        .route(
            "/openai/v1/responses/{response_id}/input_items",
            get(input_items),
        )
        .route("/v1/responses/{response_id}/cancel", post(cancel_response))
        .route("/responses/{response_id}/cancel", post(cancel_response))
        .route(
            "/openai/v1/responses/{response_id}/cancel",
            post(cancel_response),
        )
        .with_state(state)
}

async fn get_response(
    State(state): State<Arc<ResponsesReadState>>,
    caller: Option<Extension<AuthContext>>,
    Path(response_id): Path<String>,
    request: Request,
) -> Response {
    dispatch(state, caller, response_id, request, ProviderOperation::Get).await
}

async fn delete_response(
    State(state): State<Arc<ResponsesReadState>>,
    caller: Option<Extension<AuthContext>>,
    Path(response_id): Path<String>,
    request: Request,
) -> Response {
    dispatch(
        state,
        caller,
        response_id,
        request,
        ProviderOperation::Delete,
    )
    .await
}

async fn input_items(
    State(state): State<Arc<ResponsesReadState>>,
    caller: Option<Extension<AuthContext>>,
    Path(response_id): Path<String>,
    request: Request,
) -> Response {
    dispatch(
        state,
        caller,
        response_id,
        request,
        ProviderOperation::InputItems,
    )
    .await
}

async fn cancel_response(
    State(state): State<Arc<ResponsesReadState>>,
    caller: Option<Extension<AuthContext>>,
    Path(response_id): Path<String>,
    request: Request,
) -> Response {
    dispatch(
        state,
        caller,
        response_id,
        request,
        ProviderOperation::Cancel,
    )
    .await
}

// the auth dependency answers before anything else; only a provider id body is read
async fn dispatch(
    state: Arc<ResponsesReadState>,
    caller: Option<Extension<AuthContext>>,
    response_id: String,
    request: Request,
    operation: ProviderOperation,
) -> Response {
    let Some(Extension(context)) = caller else {
        return missing_key_response();
    };
    if operation != ProviderOperation::InputItems && is_polling_id(&response_id) {
        return polling(&state, &context, &response_id, operation).await;
    }
    provider::provider_flow(&state, context, response_id, request, operation).await
}

async fn polling(
    state: &ResponsesReadState,
    context: &AuthContext,
    response_id: &str,
    operation: ProviderOperation,
) -> Response {
    let principal = &context.principal;
    let fingerprint = principal
        .credential_ref
        .key_id
        .as_deref()
        .or(principal.credential_ref.token_id.as_deref());
    let caller = PollCaller::from_principal(principal, fingerprint);
    let access = PollAccess::Caller(&caller);
    match operation {
        ProviderOperation::Get => {
            match get_polled(state.polling.as_ref(), response_id, access).await {
                Ok(record) => Json(record).into_response(),
                Err(error) => polling_failure(error),
            }
        }
        ProviderOperation::Delete => {
            match delete_polled(state.polling.as_ref(), response_id, access).await {
                Ok(()) => Json(deleted_body(response_id)).into_response(),
                Err(error) => polling_failure(error),
            }
        }
        ProviderOperation::Cancel => {
            match cancel_polled(state.polling.as_ref(), response_id, access).await {
                Ok(Some(record)) => Json(record).into_response(),
                Ok(None) => Json(Json::Null).into_response(),
                Err(error) => polling_failure(error),
            }
        }
        ProviderOperation::InputItems => internal(String::from(
            "input_items must never take the polling branch",
        )),
    }
}

fn deleted_body(response_id: &str) -> JsonMap {
    let mut body = JsonMap::new();
    body.insert(
        String::from("id"),
        JsonValue::String(response_id.to_owned()),
    );
    body.insert(
        String::from("object"),
        JsonValue::String(String::from("response")),
    );
    body.insert(String::from("deleted"), JsonValue::Bool(true));
    body
}

// an uncaught polling HTTPException is a FastAPI detail body, except the owner denial, which is the shared 403 envelope
fn polling_failure(error: PollingRouteError) -> Response {
    match error {
        PollingRouteError::Forbidden(denial) => poll_denial(denial, None),
        other => {
            let status = other.status_code();
            detail_response(status, &other.detail())
        }
    }
}

const fn route_type(operation: ProviderOperation) -> RouteType {
    match operation {
        ProviderOperation::Get => RouteType::GetResponses,
        ProviderOperation::Delete => RouteType::DeleteResponses,
        ProviderOperation::Cancel => RouteType::CancelResponses,
        ProviderOperation::InputItems => RouteType::ListInputItems,
    }
}

const fn responses_call(operation: ProviderOperation) -> ResponsesCall {
    match operation {
        ProviderOperation::Get => ResponsesCall::Get,
        ProviderOperation::Delete => ResponsesCall::Delete,
        ProviderOperation::Cancel => ResponsesCall::Cancel,
        ProviderOperation::InputItems => ResponsesCall::ListInputItems,
    }
}
