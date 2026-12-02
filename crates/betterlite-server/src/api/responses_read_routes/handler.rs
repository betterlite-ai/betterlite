use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, MatchedPath, Path, Request, State};
use axum::http::Method;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_poll_state::access::{PollAccess, PollCaller};
use betterlite_core::api::responses_poll_state::is_polling_id;
use betterlite_core::api::responses_read_routes::polling::{
    PollingRoute, PollingRouteError, PollingRouteResult, run_polling_route,
};
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::responses_read_routes::error::{denial_response, internal, missing_key_response};
use crate::api::responses_read_routes::processor::ProviderOperation;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::route_type::RouteType;

mod provider;

// the three prefixes stay in lockstep: every path is registered under /v1, bare and /openai/v1
pub(crate) fn router(state: Arc<ResponsesReadState>) -> Router {
    let mut router = Router::new();
    for prefix in ["/v1", "", "/openai/v1"] {
        router = router
            .route(
                &format!("{prefix}/responses/{{response_id}}"),
                get(dispatch).delete(dispatch),
            )
            .route(
                &format!("{prefix}/responses/{{response_id}}/input_items"),
                get(dispatch),
            )
            .route(
                &format!("{prefix}/responses/{{response_id}}/cancel"),
                post(dispatch),
            );
    }
    router.with_state(state)
}

// the four routes share one handler; the matched pattern and the method name the operation
async fn dispatch(
    State(state): State<Arc<ResponsesReadState>>,
    caller: Option<Extension<AuthContext>>,
    Path(response_id): Path<String>,
    request: Request,
) -> Response {
    let Some(Extension(context)) = caller else {
        return missing_key_response();
    };
    let operation = matched_operation(&request);
    if operation != ProviderOperation::InputItems && is_polling_id(&response_id) {
        return polling(&state, &context, &response_id, operation).await;
    }
    provider::provider_flow(&state, context, response_id, request, operation).await
}

// input_items never selects polling; only the id route carries GET and DELETE at the same pattern
fn matched_operation(request: &Request) -> ProviderOperation {
    let matched = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("", MatchedPath::as_str);
    if matched.ends_with("/input_items") {
        return ProviderOperation::InputItems;
    }
    if matched.ends_with("/cancel") {
        return ProviderOperation::Cancel;
    }
    if request.method() == Method::DELETE {
        return ProviderOperation::Delete;
    }
    ProviderOperation::Get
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
            match run_polling_route(
                state.polling.as_ref(),
                response_id,
                access,
                PollingRoute::Get,
            )
            .await
            {
                Ok(PollingRouteResult::State(record)) => Json(record).into_response(),
                Err(error) => polling_failure(error),
                Ok(_) => internal(String::from("GET polling returned a mutation result")),
            }
        }
        ProviderOperation::Delete => {
            match run_polling_route(
                state.polling.as_ref(),
                response_id,
                access,
                PollingRoute::Delete,
            )
            .await
            {
                Ok(PollingRouteResult::Deleted) => Json(deleted_body(response_id)).into_response(),
                Err(error) => polling_failure(error),
                Ok(_) => internal(String::from("DELETE polling returned a non-delete result")),
            }
        }
        ProviderOperation::Cancel => {
            match run_polling_route(
                state.polling.as_ref(),
                response_id,
                access,
                PollingRoute::Cancel,
            )
            .await
            {
                Ok(PollingRouteResult::Cancelled(Some(record))) => Json(record).into_response(),
                Ok(PollingRouteResult::Cancelled(None)) => Json(DecisionJson::Null).into_response(),
                Err(error) => polling_failure(error),
                Ok(_) => internal(String::from("cancel polling returned a non-cancel result")),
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
        PollingRouteError::Forbidden(denial) => denial_response(denial.to_string(), 403, None),
        other => {
            let status = other.status_code();
            detail_response(status, &other.to_string())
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
