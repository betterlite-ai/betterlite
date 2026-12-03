use std::sync::Arc;

use super::answer::answer;
use super::{blocked, dispatch, polling, processing};
use crate::custom_headers::custom_headers;
use crate::data_generator_select::AsyncDataGenerator;
use crate::first_byte_sse::ProducedResponse;
use crate::sse_data_generator::types::StreamSource;
use axum::extract::{Extension, Request, State};
use axum::response::Response;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::responses::ResponsesAnswer;
use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;
use std::io;

use super::provider::Provider;
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_read_routes::error::{denial_response, failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::steps::{mock_params_disallowed, required_param_missing};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

pub(crate) struct CreateState {
    pub(crate) server: Arc<ServerState>,
    pub(crate) read: ResponsesReadState,
    pub(crate) pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) generator: Arc<
        dyn AsyncDataGenerator<
                (),
                Response = StreamSource,
                Stream = BoxStream<'static, Result<Bytes, io::Error>>,
            > + Send
            + Sync,
    >,
    pub(crate) guardrail: Option<Arc<dyn blocked::CreateGuardrail>>,
    pub(crate) failure: Option<Arc<dyn blocked::FailureDispatch>>,
}

pub(crate) async fn create(
    State(state): State<Arc<CreateState>>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let context = caller.map(|Extension(value)| value);
    if state.server.config.general_settings.master_key.is_some() && context.is_none() {
        return missing_key_response();
    }
    let source_key = context
        .as_ref()
        .and_then(|value| value.principal.source_key.0.as_ref());
    let Ok(auth) = default_management_auth(source_key) else {
        return internal("invalid admitted key");
    };
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => return body_too_large_response(observed, limit),
        Err(BufferError::Unreadable(_error)) => return unreadable_body_response(),
    };
    let data = match request_json(&parts, &bytes, &state.read.request_body, &state.read.limits) {
        Ok(RequestJson::Object(data)) => data,
        Ok(RequestJson::NonObject(_kind)) => return internal("expected an object"),
        Err(response) => return *response,
    };
    let poll = polling::selected(&state, &data);
    let input = PreCallInput {
        data,
        request: &parts,
        key: &auth,
        route_type: RouteType::Responses,
        version: Some(&state.read.version),
        model: None,
        skip_guardrails: false,
    };
    match state.pre_call.pre_call(input).await {
        Ok(mut prepared) => {
            prepared.data.remove("enable_tag_filtering");
            if let Some(response) = validate(&state, &prepared) {
                return response;
            }
            if poll {
                return polling::admit(Arc::clone(&state), prepared, context, &parts).await;
            }
            if let Some(guardrail) = &state.guardrail
                && let Err(error) = guardrail.check(&prepared.data).await
            {
                let stream = prepared
                    .data
                    .get("stream")
                    .and_then(|value| value.as_bool())
                    == Some(true);
                return blocked::answer(&error, stream, &auth, state.failure.as_deref()).await;
            }
            processing::respond(Arc::clone(&state), prepared, context).await
        }
        Err(error) => processing::admission_failure(error),
    }
}

fn validate(state: &CreateState, prepared: &PreCallOutput) -> Option<Response> {
    let call_id = prepared.logging.litellm_call_id.as_str();
    if let Err(error) = required_param_missing("aresponses", &prepared.data) {
        let mut failure = ProviderFailure::status(400, error.to_string());
        failure.param = WireField::Text(String::from("input"));
        return Some(failure_response(&failure, Some(call_id)));
    }
    if let Err(error) = mock_params_disallowed(
        &prepared.data,
        state.server.config.sections.mock_testing_params.allowed,
    ) {
        return Some(failure_response(
            &ProviderFailure::status(400, error.to_string()),
            Some(call_id),
        ));
    }
    None
}

pub(super) async fn execute(
    state: &CreateState,
    mut prepared: PreCallOutput,
    context: Option<AuthContext>,
) -> ProducedResponse {
    let mut headers = match processing::headers(state, &prepared, context.as_ref()) {
        Ok(headers) => headers,
        Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
    };
    let call_id = prepared.logging.litellm_call_id.clone();
    let (call, deployment) = match prepare_call(state, &mut prepared.data, context.as_ref()) {
        Ok(call) => call,
        Err(mut response) => {
            response
                .headers_mut()
                .extend(custom_headers(&headers, state.read.detailed_timing));
            return ProducedResponse::Plain(*response);
        }
    };
    headers.api_base = Some(deployment.api_base.clone());
    headers.model_id = Some(deployment.model_id.clone());
    headers.timeout = Some(deployment.timeout_seconds);
    let provider = Provider {
        server: Arc::clone(&state.server),
        deployment,
    };
    let background = call.background == Some(true);
    let mut response = match dispatch::execute(provider, call, prepared.logging).await {
        Ok(created) => {
            if let ResponsesAnswer::Responses(stamped) = &created {
                headers.hidden_params = match transcode(&stamped.hidden) {
                    Ok(hidden) => hidden,
                    Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
                };
            }
            answer(state, created, context.as_ref(), background).await
        }
        Err(error) => ProducedResponse::Plain(dispatch_failure(error, &call_id)),
    };
    let target = match &mut response {
        ProducedResponse::Plain(plain) => plain.headers_mut(),
        ProducedResponse::Streaming(streamed) => &mut streamed.headers,
    };
    target.extend(custom_headers(&headers, state.read.detailed_timing));
    response
}

fn prepare_call(
    state: &CreateState,
    data: &mut Object,
    context: Option<&AuthContext>,
) -> Result<(ResponsesCreateCall, ChatDeployment), Box<Response>> {
    if let Some(context) = context {
        let mut fields: IndexMap<String, DecisionJson> =
            transcode(data).map_err(|error| Box::new(internal(&error.to_string())))?;
        state
            .read
            .policy
            .authorize(ResponsesCall::Create, &mut fields, &context.principal)
            .map_err(|error| {
                Box::new(denial_response(
                    error.to_string(),
                    error.status_code(),
                    None,
                ))
            })?;
        *data = transcode(&fields).map_err(|error| Box::new(internal(&error.to_string())))?;
    }
    let fields = transcode(data).map_err(|error| Box::new(internal(&error.to_string())))?;
    let projection = public_request(PublicSignature::Async, &[], &fields)
        .map_err(|error| Box::new(internal(&format!("{error:?}"))))?;
    let mut call = projection.create_call().map_err(|error| {
        Box::new(failure_response(
            &ProviderFailure::status(400, format!("{error:?}")),
            None,
        ))
    })?;
    let deployment = pick_deployment(&state.server.executor, &call.model).map_err(|_error| {
        Box::new(failure_response(
            &ProviderFailure::deployment(Some(&call.model)),
            None,
        ))
    })?;
    call.model = deployment.litellm_model.clone();
    call.api_base = Some(deployment.api_base.clone());
    call.api_key = deployment.api_key.clone();
    call.timeout = Some(deployment.timeout_seconds);
    Ok((call, deployment.clone()))
}

fn dispatch_failure(error: DispatchError, call_id: &str) -> Response {
    let failure = if let DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    } = error
    {
        ProviderFailure {
            status,
            message,
            error_type: if error_type.is_empty() {
                ProviderFailure::status(status, String::new()).error_type
            } else {
                WireField::Text(error_type)
            },
            param: param.map_or(WireField::Null, WireField::Text),
            code: WireField::Text(code),
        }
    } else {
        ProviderFailure::status(500, error.to_string())
    };
    failure_response(&failure, Some(call_id))
}
