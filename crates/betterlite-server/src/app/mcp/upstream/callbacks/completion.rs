use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequestParts as _, OriginalUri};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::sampling_handler::ports::{SamplingCallError, SamplingPipeline};
use chrono::Utc;
use http::{Request, Uri};
use uuid::Uuid;

use super::Gateway;
use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::auth::master_database_auth::{master_context, project};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::logging::{LoggingRequest, build_state};
use crate::routes::chat::call_hooks::failure::{
    RaisedAt, clause_step_exception, exception, hook_exception,
};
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
        data: RequestData,
        request: &SyntheticMcpRequest,
        token: &UserAPIKeyAuth,
    ) -> RequestStep {
        let (_, output) = prepare(&self.state, token, request, &data).await?;
        Ok(output.data)
    }

    async fn guardrails(&self, data: RequestData, token: &UserAPIKeyAuth) -> RequestStep {
        let hooks = HandlerHooks {
            logging: Arc::clone(&self.state.shared.proxy_logging),
            tasks: self.state.shared.http.tracker.clone(),
        };
        let propagate = |error| {
            SamplingCallError::Propagated(Box::new(hook_exception(error, RaisedAt::Handler)))
        };
        let mut sent = convert::<RequestData, Object>(&data).map_err(propagate)?;
        hooks
            .pre_call(token, &mut sent, CallType::Acompletion)
            .await
            .map_err(propagate)?;
        convert(&sent).map_err(propagate)
    }

    async fn complete(&self, data: RequestData) -> Result<ChatResponse, SamplingCallError> {
        let completion = router_completion(&self.state)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?
            .completion;
        let success = SuccessExit::for_server(&self.state)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let (arguments, handle) = logging(&self.state, &data)?;
        let answer =
            Box::pin(completion.acompletion(arguments, Some(&handle), self.caller.as_ref()))
                .await
                .map_err(|error| classify(&error))?;
        let body = match answer {
            AsyncAnswer::Response(body) => *body,
            AsyncAnswer::Stream(mut stream) => {
                stream.close().await;
                return Err(SamplingCallError::Failed(
                    "Expected a buffered chat completion".to_owned(),
                ));
            }
        };
        let reply = FullReply {
            result: SuccessResult::Chat(body.clone()),
            answered_at: Utc::now().fixed_offset(),
        };
        success.log_full_reply(&handle.state, reply);
        serde_json::to_value(body)
            .and_then(serde_json::from_value)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))
    }
}

pub(super) async fn prepare(
    state: &Arc<ServerState>,
    caller: &UserAPIKeyAuth,
    synthetic: &SyntheticMcpRequest,
    data: &RequestData,
) -> Result<(IntakeCaller, RequestIntakeResult), SamplingCallError> {
    let request = chat_request(state, caller, synthetic)
        .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
    let (mut parts, _) = request.into_parts();
    let Ok(mut intake) = IntakeCaller::from_request_parts(&mut parts, &()).await;
    // The synthetic server belongs to the URL only. A Host header would reach the guardrails.
    intake.host = Some(format!("{}:{}", synthetic.server.0, synthetic.server.1));
    let bytes =
        serde_json::to_vec(data).map_err(|error| SamplingCallError::Failed(error.to_string()))?;
    // Sampling already authorized the model. The public chat step would apply model defaults again.
    let output = request_setup::prepare(state, &intake, &bytes).map_err(|error| {
        SamplingCallError::Propagated(Box::new(exception(error.message, error.status.as_u16())))
    })?;
    Ok((intake, output))
}

fn logging(
    state: &ServerState,
    arguments: &RequestData,
) -> Result<(RequestData, LoggingHandle), SamplingCallError> {
    let invalid = |error: ProxyHookError| SamplingCallError::Failed(error.to_string());
    let mut data = convert::<RequestData, Object>(arguments).map_err(invalid)?;
    let call_id = Uuid::new_v4().to_string();
    let logged = build_state(LoggingRequest {
        data: &mut data,
        route_type: RouteType::Completion,
        start_time: Utc::now().fixed_offset(),
        call_id: &call_id,
        loggers: state.callback_loggers.resolver().as_ref(),
        redactor: &state.redactor,
    })
    .map_err(|error| SamplingCallError::Propagated(Box::new(clause_step_exception(error))))?;
    let handle = LoggingHandle {
        state: Arc::new(Mutex::new(logged)),
        correlation: Arc::default(),
        deferred: Arc::default(),
    };
    Ok((convert(&data).map_err(invalid)?, handle))
}

fn classify(error: &RouterError) -> SamplingCallError {
    if matches!(
        error.class,
        ErrorClass::Authentication(_)
            | ErrorClass::PermissionDenied(_)
            | ErrorClass::BudgetExceeded(_)
            | ErrorClass::RateLimit(_)
            | ErrorClass::ContextWindowExceeded(_)
            | ErrorClass::ServiceUnavailable(_)
    ) {
        let status = error.class.metadata().status_code;
        return SamplingCallError::Propagated(Box::new(exception(error.to_string(), status)));
    }
    SamplingCallError::Failed(error.to_string())
}
