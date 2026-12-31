use super::router_port::VectorStoreRouter;
use super::sdk::{Arguments, InvokeError};
use super::{Routes, Stores, sdk, timeout_response};
use crate::api::responses_read_routes::error::pre_call_failure;
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_store_routes::projection::{self, FailureReply, error_response};
use crate::app::inference::route_ports::vector_store::user_vector_stores;
use crate::messages_call::plan::{MessagesRouteInput, route_input};
use crate::messages_call::steps::mock_params_disallowed;
use crate::messages_call::{MessagesCallError, merge_overrides};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::sse_error_frames::{ErrorFields, exception_detail_parts};
use crate::state::ServerState;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_core::api::vector_search_execution::error::SearchError;
use betterlite_core::api::vector_store_http_create_read::error::CreateReadError;
use betterlite_core::api::vector_store_http_write::error::{HeaderMap, WriteError};
use betterlite_core::api::vector_store_search::error::{
    SdkRaise, VectorStoreSearchError as SdkError, failure,
};
use betterlite_error::envelope::WireField;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::router_call_contract::error::GenericError;
use serde_path_to_error::Segment;

const USER_CONFIG: &str = "user_config";

pub(super) async fn run(
    state: &Routes,
    stores: &Stores,
    key: &UserAPIKeyAuth,
    request: &Parts,
    (route_type, data): (RouteType, Object),
) -> Response {
    let input = PreCallInput {
        data,
        request,
        key,
        route_type,
        version: state.version.as_deref(),
        model: None,
        skip_guardrails: false,
    };
    let mut processed = match state.step.pre_call(input).await {
        Ok(admitted) => admitted,
        Err(error) => return pre_call_failure(error),
    };
    let reply = FailureReply {
        state,
        key,
        id: &processed.logging.litellm_call_id,
    };
    let (args, merged, user_config) = match arguments(&reply, request, stores, &processed.data) {
        Ok(built) => built,
        Err(response) => return *response,
    };
    let routing = (route_type, &processed.data, merged);
    match Box::pin(route_call(&reply, request, routing, user_config)).await {
        Ok(Some(Ok(body))) => return projection::success(state, key, route_type, &processed, body),
        Ok(Some(Err(error))) => return router_failure(&reply, request, &error),
        Ok(None) => {}
        Err(response) => return *response,
    }
    let logging = &mut processed.logging;
    let result = Box::pin(invoke(&state.server, stores, route_type, args, logging)).await;
    match result {
        Ok(body) => projection::success(state, key, route_type, &processed, body),
        Err(error) => sdk_failure(state, key, request, &error, &logging.litellm_call_id),
    }
}

fn arguments(
    reply: &FailureReply<'_>,
    request: &Parts,
    stores: &Stores,
    prepared: &Object,
) -> Result<(Arguments, Object, Option<JsonValue>), Box<Response>> {
    let sections = &reply.state.server.config.sections;
    let allowed = sections.mock_testing_params.allowed;
    if let Err(error) = mock_params_disallowed(prepared, allowed) {
        let failure = MessagesCallError::Steps(error);
        let (message, fields) = exception_detail_parts(&failure.http_detail().unwrap_or_default());
        return Err(Box::new(error_response(
            reply,
            request,
            &ProviderFailure::status(failure.status(), message),
            None,
            fields.unwrap_or_default(),
        )));
    }
    let mut data = prepared.clone();
    data.remove("enable_tag_filtering");
    if ["api_key", "api_base", USER_CONFIG]
        .into_iter()
        .all(|name| !data.contains_key(name))
    {
        merge_overrides(&mut data);
    }
    let user_config = take_user_config(&mut data);
    match stores.credentials.fill_missing(&mut data) {
        Ok(Some(name)) => tracing::debug!(credential = %name, "the credential matched none"),
        Ok(None) => {}
        Err(error) => return Err(Box::new(detail_response(400, &error.to_string()))),
    }
    let parsed = serde_path_to_error::deserialize(JsonValue::Object(data.clone()));
    parsed
        .map(|args| (args, data, user_config))
        .map_err(|error| {
            let detail = if let Some(Segment::Map { key }) = error.path().iter().next() {
                format!("the {key} field has an invalid type")
            } else {
                "a vector store request field has an invalid type".to_owned()
            };
            Box::new(detail_response(400, &detail))
        })
}

// route_request's api_key branch comes first and hands user_config to the router with the rest
fn take_user_config(data: &mut Object) -> Option<JsonValue> {
    if data.contains_key("api_key") || data.contains_key("api_base") {
        return None;
    }
    data.remove(USER_CONFIG)
}

// a refused user_config answers as _handle_llm_api_exception does, with the field it names as param
fn refused(reply: &FailureReply<'_>, request: &Parts, refusal: UserConfigRefusal) -> Box<Response> {
    let mut failure = ProviderFailure::status(refusal.status(), refusal.to_string());
    if let UserConfigRefusal::Invalid { param, .. } = refusal {
        failure.param = param.map_or(WireField::Null, WireField::Text);
    }
    let fields = ErrorFields::new();
    Box::new(error_response(reply, request, &failure, None, fields))
}

// route_request's user_config branch, then its llm_router branch; None while neither runs, so the route calls the SDK itself
async fn route_call(
    reply: &FailureReply<'_>,
    request: &Parts,
    (route, prepared, data): (RouteType, &Object, Object),
    user_config: Option<JsonValue>,
) -> Result<Option<Result<Field, GenericError>>, Box<Response>> {
    if let Some(config) = user_config {
        let router = user_vector_stores(&reply.state.server, config)
            .await
            .map_err(|refusal| refused(reply, request, refusal))?;
        return Ok(Box::pin(routed(router.as_ref(), route, data, None)).await);
    }
    let Some(router) = reply.state.router.as_deref() else {
        return Ok(None);
    };
    // Route on the original overrides and caller credentials, before filling named credentials.
    let input = route_input(
        <&str>::from(route),
        prepared,
        auth_is_proxy_admin(reply.key),
        None,
    );
    Ok(Box::pin(routed(router, route, data, Some(&input))).await)
}

async fn routed(
    router: &dyn VectorStoreRouter,
    route: RouteType,
    data: Object,
    input: Option<&MessagesRouteInput>,
) -> Option<Result<Field, GenericError>> {
    if route == RouteType::VectorStoreCreate {
        return router.create(data, input).await;
    }
    router.search(data, input).await
}

// a router failure answers as the SDK's own failure does: the status and fields its class carries, and the provider headers it kept
fn router_failure(reply: &FailureReply<'_>, request: &Parts, error: &GenericError) -> Response {
    let mut provider = ProviderFailure::from_class(&error.class());
    let redactor = &reply.state.server.executor.redactor;
    provider.message = redactor.redact_string(&provider.message);
    let headers: Option<HeaderMap> = match error {
        GenericError::Failed(failure) => failure.response_headers.as_deref().map(|held| {
            held.0
                .iter()
                .map(|(name, value)| (name.clone(), Field::Text(value.clone())))
                .collect()
        }),
        GenericError::UnknownCallType(_) => None,
    };
    error_response(
        reply,
        request,
        &provider,
        headers.as_ref(),
        ErrorFields::new(),
    )
}

pub(super) async fn invoke(
    server: &ServerState,
    stores: &Stores,
    route: RouteType,
    args: Arguments,
    logging: &mut LoggingState,
) -> Result<Field, InvokeError> {
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &server.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: server.virtual_key_auth.clock.now().fixed_offset(),
    };
    let mut log = LogContext {
        state: logging,
        env: &env,
    };
    Box::pin(sdk::execute(server, stores, route, args, &mut log)).await
}

fn sdk_failure(
    state: &Routes,
    key: &UserAPIKeyAuth,
    request: &Parts,
    cause: &InvokeError,
    id: &str,
) -> Response {
    let error = match cause {
        InvokeError::Sdk(source) => source,
        InvokeError::Deadline(_) => return timeout_response(),
        InvokeError::Policy(_)
        | InvokeError::Transport(_)
        | InvokeError::Worker(_)
        | InvokeError::Closed(_) => {
            tracing::error!(%cause, "vector store transport unavailable");
            return internal_error();
        }
    };
    let redactor = &state.server.executor.redactor;
    let provider = match failure(error, redactor) {
        SdkRaise::Exception(raised) => ProviderFailure {
            message: redactor.redact_string(&raised.message),
            status: raised.status,
            error_type: raised.kind,
            param: raised.param,
            code: raised.code,
        },
        SdkRaise::TypeError(raised) => {
            ProviderFailure::status(400, redactor.redact_string(&raised.message))
        }
    };
    error_response(
        &FailureReply { state, key, id },
        request,
        &provider,
        provider_headers(error),
        ErrorFields::new(),
    )
}

pub(super) const fn provider_headers(error: &SdkError) -> Option<&HeaderMap> {
    match error {
        SdkError::Search {
            source: SearchError::Provider(exception),
            ..
        }
        | SdkError::Create {
            source: CreateReadError::Write(WriteError::Provider(exception)),
            ..
        } => Some(&exception.headers),
        SdkError::Unsupported { .. }
        | SdkError::InvalidProvider { .. }
        | SdkError::UnresolvedProvider { .. }
        | SdkError::InvalidEmbeddingExecutor
        | SdkError::Field { .. }
        | SdkError::Logging(_)
        | SdkError::Timeout(_)
        | SdkError::Encode(_)
        | SdkError::Search { .. }
        | SdkError::Create { .. } => None,
    }
}
