use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequestParts as _, OriginalUri};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::tags::apply_header_tags;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_core::operation::chat::{ChatFailure, ChatRequest as RoutedChat, ChatResult};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_core::routes::CallType;
use betterlite_error::normalize::{class::Class, provider::provider_facts};
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_mcp::mcp::sampling_handler::ports::{SamplingCallError, SamplingPipeline};
use betterlite_server_mcp::mcp::sampling_handler::request::{build_sampling_request, header_map};
use betterlite_server_mcp::mcp::sampling_handler::wiring::SamplingContext;
use http::{Request, Uri, header::HOST};

use super::Gateway;
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::pre_call::pre_call_step;
use crate::auth::master_database_auth::{master_context, project};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::failure::{
    RaisedAt, clause_step_exception, exception, hook_exception,
};
use crate::routes::chat::call_hooks::{CallFailure, RouteHooks, dispatch_call};
use crate::routes::chat::provider_fields::provider_body;
use crate::routing::router_weights;
use crate::state::ServerState;

pub(super) fn chat_request(
    state: &Arc<ServerState>,
    caller: &UserAPIKeyAuth,
    synthetic: &SyntheticMcpRequest,
) -> Result<Request<Body>, http::Error> {
    let identity = master_context(caller).unwrap_or_else(|| project(caller, None, false));
    // Authorization targets chat, while intake reads the original MCP path and resolved peer.
    let mut request = Request::post("/chat/completions")
        .extension(OriginalUri(synthetic.path.parse::<Uri>()?))
        .header(
            HOST,
            format!("{}:{}", synthetic.server.0, synthetic.server.1),
        )
        .extension(Arc::clone(state))
        .extension(state.shared.http.tracker.clone())
        .extension(identity);
    if let Some((host, port)) = &synthetic.client
        && let Ok(ip) = host.parse::<IpAddr>()
    {
        request = request.extension(ConnectInfo(SocketAddr::new(ip, *port)));
    }
    for (name, value) in &synthetic.headers {
        request = request.header(name.as_slice(), value.as_slice());
    }
    request.body(Body::empty())
}

type RequestStep = Result<RequestData, SamplingCallError>;

#[async_trait]
impl SamplingPipeline for Gateway {
    async fn enrich(
        &self,
        mut data: RequestData,
        request: &SyntheticMcpRequest,
        _token: &UserAPIKeyAuth,
    ) -> RequestStep {
        apply_header_tags(&mut data, &header_map(request), ApiLimits::default());
        Ok(data)
    }

    async fn guardrails(&self, data: RequestData, _token: &UserAPIKeyAuth) -> RequestStep {
        // The gateway's pre-call step runs guardrails and returns the logging state needed for dispatch.
        Ok(data)
    }

    async fn complete(&self, data: RequestData) -> Result<ChatResponse, SamplingCallError> {
        let caller = self
            .caller
            .as_ref()
            .ok_or_else(|| SamplingCallError::Failed("Missing MCP caller".to_owned()))?;
        let (intake, output) = Box::pin(prepare(self, data, caller)).await?;
        let hooks = RouteHooks::for_key(
            &self.state,
            caller.clone(),
            &intake.headers,
            CallType::Acompletion,
        );
        Box::pin(dispatch(&self.state, &intake, hooks, output)).await
    }
}

pub(super) async fn prepare(
    gateway: &Gateway,
    data: RequestData,
    caller: &UserAPIKeyAuth,
) -> Result<(IntakeCaller, PreCallOutput), SamplingCallError> {
    let context = SamplingContext {
        raw_headers: Some(&gateway.headers),
        client_ip: gateway.client_ip.as_deref(),
    };
    let synthetic = build_sampling_request(&context, &gateway.exclusions);
    let request = chat_request(&gateway.state, caller, &synthetic)
        .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
    let (mut parts, _) = request.into_parts();
    let Ok(intake) = IntakeCaller::from_request_parts(&mut parts, &()).await;
    let input = PreCallInput {
        data: serde_json::to_vec(&data)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?,
        request: &parts,
        key: caller,
        route_type: RouteType::Completion,
        version: None,
        model: None,
        skip_guardrails: false,
    };
    let output = pre_call_step(&gateway.state)
        .pre_call(input)
        .await
        .map_err(|error| {
            SamplingCallError::Propagated(Box::new(clause_step_exception(error.failure)))
        })?;
    Ok((intake, output))
}

fn provider_request(data: &Object) -> Result<(ChatRequest, bool), SamplingCallError> {
    let mut fields = provider_body(data, data, []);
    fields.remove("api_version");
    let bytes = serde_json::to_vec(&fields)
        .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
    let request =
        ChatRequest::parse(&bytes).map_err(|error| SamplingCallError::Failed(error.to_string()))?;
    Ok((request, first_message_has_content(&bytes)))
}

async fn dispatch(
    state: &ServerState,
    intake: &IntakeCaller,
    hooks: RouteHooks,
    output: PreCallOutput,
) -> Result<ChatResponse, SamplingCallError> {
    let (mut request, has_content) = provider_request(&output.data)?;
    // The deployment selects the provider model. Leaving a client alias would overwrite its answer.
    let model = request.model.take();
    let scope = router_weights::scope(intake, model.as_deref()).await;
    let deployment = scope
        .pick(&state.executor)
        .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
    let (id, mut hooked) = hooks.attach(output);
    let operation = Operation::Chat(RoutedChat {
        call_id: id.clone(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        first_message_has_content: has_content,
        calls: state
            .chat_calls()
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?,
        logging: Some(Arc::clone(&hooked.logging)),
    });
    let pipeline = Dispatch::new(
        vec![deployment.clone()],
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    );
    let result = dispatch_call(&pipeline, operation, &id, Some(&mut hooked))
        .await
        .map_err(|failure| classify(state, failure))?;
    let CallResult::Chat(ChatResult::Completion(answer)) = result else {
        return Err(SamplingCallError::Failed(
            "Expected a buffered chat completion".to_owned(),
        ));
    };
    serde_json::from_slice(&answer.body)
        .map_err(|error| SamplingCallError::Failed(error.to_string()))
}

fn classify(state: &ServerState, failure: CallFailure<DispatchError>) -> SamplingCallError {
    let error = match failure {
        CallFailure::Hook(error) => {
            return SamplingCallError::Propagated(Box::new(hook_exception(
                error,
                RaisedAt::Handler,
            )));
        }
        CallFailure::Call(error) => error,
    };
    if let DispatchError::Chat {
        source: ChatFailure::Route(ChatError::Provider { response }),
    } = &error
    {
        let facts = provider_facts(response.status, &response.body, &state.redactor);
        if matches!(
            facts.class,
            Class::AuthenticationError
                | Class::PermissionDeniedError
                | Class::BudgetExceededError
                | Class::RateLimitError
                | Class::ContextWindowExceededError
                | Class::ServiceUnavailableError
        ) {
            return SamplingCallError::Propagated(Box::new(exception(
                error.to_string(),
                response.status,
            )));
        }
    }
    SamplingCallError::Failed(error.to_string())
}
