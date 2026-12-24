use std::sync::{Arc, Mutex};

pub(crate) use super::admission::create;
use super::answer::{AnswerRequest, RequestLog, answer};
use super::chat::BridgedReply;
use super::dispatch::Called;
use super::{blocked, dispatch, processing};
use crate::app::inference::success_logging::SuccessExit;
use crate::custom_headers::{custom_headers, input::CustomHeadersInput};
use crate::data_generator_select::AsyncDataGenerator;
use crate::first_byte_sse::ProducedResponse;
use crate::sse_data_generator::types::StreamSource;
use axum::response::Response;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;
use std::io;

use super::provider::Provider;
use crate::api::responses_read_routes::error::{denial_response, failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call_step::{PreCall, PreCallOutput};
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::simple_shuffle::pick_deployment;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_tokenizer::count::Counter;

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
    // built once per mount, like the Messages gateway keeps its chat; a setup error answers at request time
    pub(crate) chat: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
}

pub(super) fn request_tool_calls(
    server: &ServerState,
    source_key: Option<&UserAPIKeyAuth>,
) -> Arc<DualLocalCache> {
    caller_tool_calls(
        &server.shared.tool_calls,
        server.config.general_settings.master_key.is_some(),
        source_key,
    )
}

pub(super) async fn execute(
    state: &CreateState,
    mut prepared: PreCallOutput,
    context: Option<AuthContext>,
    client_model: Option<String>,
    counter: Option<Arc<Counter>>,
) -> ProducedResponse {
    let source_key = context
        .as_ref()
        .and_then(|caller| caller.principal.source_key.0.as_ref());
    let mut headers = match processing::headers(&state.read.version, &prepared, source_key) {
        Ok(headers) => headers,
        Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
    };
    let (call, deployment, exit) = match prepare_call(state, &mut prepared.data, context.as_ref()) {
        Ok(prepared_call) => prepared_call,
        Err(mut response) => {
            let target = response.headers_mut();
            target.extend(custom_headers(&headers, state.read.detailed_timing));
            return ProducedResponse::Plain(*response);
        }
    };
    headers.api_base = Some(deployment.api_base.clone());
    headers.model_id = Some(deployment.model_id.clone());
    headers.timeout = Some(deployment.timeout_seconds);
    let provider = Provider {
        server: Arc::clone(&state.server),
        deployment,
        chat: state.chat.clone(),
        tool_calls: request_tool_calls(&state.server, source_key),
        bridged: BridgedReply::default(),
    };
    let request = AnswerRequest {
        context: context.as_ref(),
        background: call.background == Some(true),
        request_data: &prepared.data,
        client_model: client_model.as_deref(),
        counter: counter.as_ref(),
    };
    let called = dispatch::execute(provider, call, prepared.logging).await;
    complete(state, called, exit, &mut headers, &request).await
}

async fn complete(
    state: &CreateState,
    called: Called,
    exit: SuccessExit,
    headers: &mut CustomHeadersInput,
    request: &AnswerRequest<'_>,
) -> ProducedResponse {
    let mut response = match called.logging {
        // the request's state is back in the route's hands, shared with the exit that logs its success
        Some(logging) => {
            let log = RequestLog {
                state: Arc::new(Mutex::new(logging)),
                exit,
                bridged: called.bridged,
            };
            answered(state, called.result, headers, request, &log).await
        }
        None => ProducedResponse::Plain(internal("the Responses call kept its logging state")),
    };
    let target = match &mut response {
        ProducedResponse::Plain(plain) => plain.headers_mut(),
        ProducedResponse::Streaming(streamed) => &mut streamed.headers,
    };
    target.extend(custom_headers(headers, state.read.detailed_timing));
    response
}

async fn answered(
    state: &CreateState,
    result: Result<ResponsesResult, DispatchError>,
    headers: &mut CustomHeadersInput,
    request: &AnswerRequest<'_>,
    log: &RequestLog,
) -> ProducedResponse {
    match result {
        Ok(created) => {
            let hidden = if let ResponsesResult::Responses(stamped) = &created {
                transcode(&stamped.hidden).map(|hidden| headers.hidden_params = hidden)
            } else {
                Ok(())
            };
            match hidden {
                Ok(()) => answer(state, created, request, &headers.hidden_params, log).await,
                Err(error) => ProducedResponse::Plain(internal(&error.to_string())),
            }
        }
        Err(error) => ProducedResponse::Plain(dispatch_failure(
            error,
            headers.call_id.as_deref().unwrap_or_default(),
        )),
    }
}

fn prepare_call(
    state: &CreateState,
    data: &mut Object,
    context: Option<&AuthContext>,
) -> Result<(ResponsesCreateCall, ChatDeployment, SuccessExit), Box<Response>> {
    authorize(state, data, context)?;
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
    call.model.clone_from(&deployment.litellm_model);
    call.api_base = Some(deployment.api_base.clone());
    call.api_key.clone_from(&deployment.api_key);
    call.timeout = Some(deployment.timeout_seconds);
    // built before the call, so a logging wiring that fails to start costs no provider call
    let exit = SuccessExit::for_server(&state.server)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    Ok((call, deployment.clone(), exit))
}

fn authorize(
    state: &CreateState,
    data: &mut Object,
    context: Option<&AuthContext>,
) -> Result<(), Box<Response>> {
    if let Some(caller) = context {
        let mut fields: IndexMap<String, DecisionJson> =
            transcode(data).map_err(|error| Box::new(internal(&error.to_string())))?;
        state
            .read
            .policy
            .authorize(ResponsesCall::Create, &mut fields, &caller.principal)
            .map_err(|error| {
                Box::new(denial_response(
                    error.to_string(),
                    error.status_code(),
                    None,
                ))
            })?;
        *data = transcode(&fields).map_err(|error| Box::new(internal(&error.to_string())))?;
    }
    Ok(())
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
