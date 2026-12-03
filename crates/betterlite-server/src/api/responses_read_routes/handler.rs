use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, MatchedPath, Path, Request, State};
use axum::http::Method;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_poll_state::access::{PollAccess, PollCaller};
use betterlite_core::api::responses_poll_state::is_polling_id;
use betterlite_core::api::responses_read_routes::polling::{
    PollingRoute, PollingRouteError, PollingRouteResult, run_polling_route,
};
use betterlite_models::decisions::Json as DecisionJson;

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
    Box::pin(provider::provider_flow(
        &state,
        context,
        response_id,
        request,
        operation,
    ))
    .await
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
    let route = match operation {
        ProviderOperation::Get => PollingRoute::Get,
        ProviderOperation::Delete => PollingRoute::Delete,
        ProviderOperation::Cancel => PollingRoute::Cancel,
        ProviderOperation::InputItems => {
            return internal("input_items must never take the polling branch");
        }
    };
    let caller = poll_caller(context);
    let result = run_polling_route(
        state.polling.as_ref(),
        response_id,
        PollAccess::Caller(&caller),
        route,
    )
    .await;
    polling_result(operation, response_id, result)
}

fn poll_caller(context: &AuthContext) -> PollCaller {
    let principal = &context.principal;
    let fingerprint = principal
        .credential_ref
        .key_id
        .as_deref()
        .or(principal.credential_ref.token_id.as_deref());
    PollCaller::from_principal(principal, fingerprint)
}

fn polling_result(
    operation: ProviderOperation,
    response_id: &str,
    result: Result<PollingRouteResult, PollingRouteError>,
) -> Response {
    match (operation, result) {
        (ProviderOperation::Get, Ok(PollingRouteResult::State(record)))
        | (ProviderOperation::Cancel, Ok(PollingRouteResult::Cancelled(Some(record)))) => {
            Json(record).into_response()
        }
        (ProviderOperation::Delete, Ok(PollingRouteResult::Deleted)) => {
            Json(deleted_body(response_id)).into_response()
        }
        (ProviderOperation::Cancel, Ok(PollingRouteResult::Cancelled(None))) => {
            Json(DecisionJson::Null).into_response()
        }
        (_, Err(error)) => polling_failure(error),
        (ProviderOperation::Get, Ok(_)) => internal("GET polling returned a mutation result"),
        (ProviderOperation::Delete, Ok(_)) => {
            internal("DELETE polling returned a non-delete result")
        }
        (ProviderOperation::Cancel, Ok(_)) => {
            internal("cancel polling returned a non-cancel result")
        }
        (ProviderOperation::InputItems, _) => {
            internal("input_items must never take the polling branch")
        }
    }
}

#[derive(serde::Serialize)]
struct DeletedPollingResponse<'response> {
    id: &'response str,
    object: &'static str,
    deleted: bool,
}

fn deleted_body(response_id: &str) -> DeletedPollingResponse<'_> {
    DeletedPollingResponse {
        id: response_id,
        object: "response",
        deleted: true,
    }
}

// an uncaught polling HTTPException is a FastAPI detail body, except the owner denial, which is the shared 403 envelope
fn polling_failure(error: PollingRouteError) -> Response {
    match error {
        PollingRouteError::Forbidden(denial) => denial_response(denial.to_string(), 403, None),
        other @ (PollingRouteError::CacheUnavailable { .. }
        | PollingRouteError::NotFound { .. }
        | PollingRouteError::MutationFailed { .. }
        | PollingRouteError::Store(_)) => {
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
