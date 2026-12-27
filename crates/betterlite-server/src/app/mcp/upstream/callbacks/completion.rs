use std::mem;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequestParts as _, OriginalUri};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_headers::{ForwardedHeaders, HeaderValue};
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_mcp::server_utils::synthetic::SyntheticMcpRequest;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::sampling_handler::ports::{SamplingCallError, SamplingPipeline};
use chrono::Utc;
use http::{Request, Uri};
use secrecy::SecretString;

use super::{Gateway, Target};
use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::shadow_eval::shadow_routers;
use crate::app::inference::success_logging::FullReply;
use crate::auth::master_database_auth::{master_context, project};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception, hook_exception};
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

pub(super) fn hook_error(error: ProxyHookError) -> SamplingCallError {
    if matches!(
        error,
        ProxyHookError::Http { .. } | ProxyHookError::Proxy(_)
    ) {
        return SamplingCallError::Propagated(Box::new(hook_exception(error, RaisedAt::Handler)));
    }
    SamplingCallError::Failed(error.to_string())
}

type RequestStep = Result<RequestData, SamplingCallError>;

// Intake resolves the model group after global forwarding. Only the transport needs the final values.
fn take_headers(data: &mut RequestData) -> Result<Option<ForwardedHeaders>, SamplingCallError> {
    let Some(value) = data.shift_remove("headers") else {
        return Ok(None);
    };
    let Json::Object(headers) = value else {
        return Err(SamplingCallError::Failed(
            "Invalid sampling headers".to_owned(),
        ));
    };
    let mut forwarded = ForwardedHeaders::new();
    for (name, header) in headers {
        let Json::Text(text) = header else {
            return Err(SamplingCallError::Failed(format!("Invalid header {name}")));
        };
        forwarded.insert(name, HeaderValue::Credential(SecretString::from(text)));
    }
    Ok(Some(forwarded))
}

#[async_trait]
impl SamplingPipeline for Gateway {
    async fn enrich(
        &self,
        data: RequestData,
        request: &SyntheticMcpRequest,
        token: &UserAPIKeyAuth,
    ) -> RequestStep {
        let caller = intake(&self.state, token, request).await?;
        let bytes = serde_json::to_vec(&data)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        // Public chat defaults could replace the model already authorized for sampling.
        let mut output = request_setup::prepare(&self.state, &caller, &bytes).map_err(|error| {
            SamplingCallError::Propagated(Box::new(exception(error.message, error.status.as_u16())))
        })?;
        let mut enriched = mem::take(&mut output.data);
        enriched.shift_remove("secret_fields");
        output.backend.headers = take_headers(&mut enriched)?;
        output.secret_fields.raw_headers.clear();
        let key = if let Some(Json::Text(secret)) = enriched.shift_remove("api_key") {
            Some(SecretString::from(secret))
        } else {
            None
        };
        let target = Target {
            state: Arc::clone(&self.state),
            key,
            intake: output,
        };
        self.target.set(Arc::new(target)).map_err(|_| {
            SamplingCallError::Failed("sampling request already prepared".to_owned())
        })?;
        Ok(enriched)
    }

    async fn guardrails(&self, data: RequestData, token: &UserAPIKeyAuth) -> RequestStep {
        let hooks = HandlerHooks {
            logging: Arc::clone(&self.state.shared.proxy_logging),
            tasks: self.state.shared.http.tracker.clone(),
        };
        let mut sent = convert::<RequestData, Object>(&data).map_err(hook_error)?;
        hooks
            .pre_call(token, &mut sent, CallType::Acompletion)
            .await
            .map_err(hook_error)?;
        convert(&sent).map_err(hook_error)
    }

    async fn complete(&self, data: RequestData) -> Result<ChatResponse, SamplingCallError> {
        // A sampling call needs the same independent log and shared completion as a judge call.
        let mut routers = shadow_routers(&self.state)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        if let Some(target) = self.target.get() {
            bind(target, &mut routers.completion);
        }
        let handle = routers
            .logging
            .start(&data)
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let answer = Box::pin(routers.completion.acompletion(
            data,
            Some(&handle),
            self.caller.as_ref(),
        ))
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
        routers.logging.success.log_full_reply(&handle.state, reply);
        convert(&body).map_err(|error| SamplingCallError::Failed(error.to_string()))
    }
}

pub(super) async fn intake(
    state: &Arc<ServerState>,
    caller: &UserAPIKeyAuth,
    synthetic: &SyntheticMcpRequest,
) -> Result<IntakeCaller, SamplingCallError> {
    let request = chat_request(state, caller, synthetic)
        .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
    let (mut parts, _) = request.into_parts();
    let Ok(mut intake) = IntakeCaller::from_request_parts(&mut parts, &()).await;
    // The synthetic server belongs to the URL only. A Host header would reach the guardrails.
    intake.host = Some(format!("{}:{}", synthetic.server.0, synthetic.server.1));
    Ok(intake)
}

// Keep the gateway's routing, checks, cooldowns, counters and fallbacks, including for retries.
fn bind(target: &Arc<Target>, router: &mut RouterCompletion) {
    let parts = &router.parts;
    router.parts = Arc::new(RouterCompletionParts {
        async_target: Arc::<Target>::clone(target),
        sync_target: Arc::clone(&parts.sync_target),
        api_base: Arc::clone(&parts.api_base),
        routing: Arc::clone(&parts.routing),
        stamps: Arc::clone(&parts.stamps),
        fallbacks: Arc::clone(&parts.fallbacks),
        helpers: Arc::clone(&parts.helpers),
        streams: Arc::clone(&parts.streams),
        reasoning: Arc::clone(&parts.reasoning),
        compaction: Arc::clone(&parts.compaction),
        scheduler: Arc::clone(&parts.scheduler),
        metrics: Arc::clone(&parts.metrics),
        clients: Arc::clone(&parts.clients),
        prompts: Arc::clone(&parts.prompts),
        silent: parts.silent.clone(),
        clock: Arc::clone(&parts.clock),
        metadata: Arc::clone(&parts.metadata),
        bridge: Arc::clone(&parts.bridge),
    });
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
