use super::{Gateway, Target};
use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::shadow_eval::shadow_routers;
use crate::app::inference::success_logging::FullReply;
use crate::app::mcp::upstream::transport::Services;
use crate::auth::master_database_auth::{master_context, project};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception, hook_exception};
use crate::state::ServerState;
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequestParts as _, OriginalUri};
use betterlite_auth::auth_common_checks::context::team_aliases;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_headers::{HeaderValue, RequestHeaders};
use betterlite_core::api::request_intake::input::RequestIntakeResult;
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
use betterlite_server_mcp::mcp::sampling_handler::ports::SamplingCallError::{Failed, Propagated};
use betterlite_server_mcp::mcp::sampling_handler::ports::{SamplingCallError, SamplingPipeline};
use http::{Request, Uri};
use secrecy::SecretString;
use std::mem;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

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
    if let ProxyHookError::Http { .. } | ProxyHookError::Proxy(_) = error {
        return Propagated(Box::new(hook_exception(error, RaisedAt::Handler)));
    }
    Failed(error.to_string())
}

fn forward_headers(
    gateway: &Gateway,
    original: &RequestData,
    output: &mut RequestIntakeResult,
    token: &UserAPIKeyAuth,
) -> Result<(), SamplingCallError> {
    let raw = mem::take(&mut output.secret_fields.raw_headers);
    let settings = &gateway.state.config.sections.request_headers;
    if settings.model_group_forwarding.is_none() || settings.forward_client_headers {
        return Ok(());
    }
    // Intake filters names before logging and masks credential values in the snapshot.
    let Some(Json::Object(proxy)) = output.data.get("proxy_server_request") else {
        return Err(Failed("Missing sampling request snapshot".to_owned()));
    };
    let Some(Json::Object(approved)) = proxy.get("headers") else {
        return Err(Failed("Missing sampling header snapshot".to_owned()));
    };
    let headers = raw
        .into_iter()
        .filter(|(name, _)| approved.contains_key(name))
        .map(|(name, value)| (name, HeaderValue::Credential(SecretString::from(value))))
        .collect();
    let mut fields: RequestData = convert(token).map_err(hook_error)?;
    fields.retain(|_, value| !matches!(value, Json::Null));
    let principal = convert(&fields).map_err(hook_error)?;
    let service = RequestHeaders {
        settings,
        model_access: &gateway.model_access(),
        limits: ApiLimits::default(),
        otel_enabled: false,
    };
    let aliases = team_aliases(Some(token));
    output.backend.headers = service
        .model_group_headers(original, &headers, &principal, &aliases)
        .map_err(|error| Failed(error.to_string()))?;
    Ok(())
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
        let caller = intake(&self.state, token, request).await?;
        let bytes = serde_json::to_vec(&data).map_err(|error| Failed(error.to_string()))?;
        // Public chat defaults could replace the model already authorized for sampling.
        let mut output = request_setup::prepare(&self.state, &caller, &bytes).map_err(|error| {
            Propagated(Box::new(exception(error.message, error.status.as_u16())))
        })?;
        forward_headers(self, &data, &mut output, token)?;
        let mut enriched = mem::take(&mut output.data);
        enriched.shift_remove("secret_fields");
        enriched.shift_remove("headers");
        let router = router_completion(&self.state).map_err(|error| Failed(error.to_string()))?;
        let target = Target {
            state: Arc::clone(&self.state),
            clock: Arc::clone(&router.completion.parts.clock),
            services: Services::shared(&self.state)
                .await
                .map_err(|error| Failed(error.to_string()))?,
            key: convert(&enriched.shift_remove("api_key")).map_err(hook_error)?,
            intake: output,
        };
        self.target
            .set(Arc::new(target))
            .map_err(|_existing| Failed("sampling request already prepared".to_owned()))?;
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
        let mut routers = shadow_routers(&self.state).map_err(|error| Failed(error.to_string()))?;
        if let Some(target) = self.target.get() {
            bind(target, &mut routers.completion);
        }
        let logging = &routers.logging;
        let handle = logging
            .start(&data)
            .map_err(|error| Failed(error.to_string()))?;
        let completion = &routers.completion;
        let call = completion.acompletion(data, Some(&handle), self.caller.as_ref());
        let answer = Box::pin(call).await.map_err(|error| classify(&error))?;
        let body = match answer {
            AsyncAnswer::Response(body) => *body,
            AsyncAnswer::Stream(mut stream) => {
                stream.close().await;
                return Err(Failed("Unexpected stream".to_owned()));
            }
        };
        let reply = FullReply {
            result: SuccessResult::Chat(body.clone()),
            answered_at: completion.parts.clock.now(),
        };
        logging.success.log_full_reply(&handle.state, reply);
        convert(&body).map_err(|error| Failed(error.to_string()))
    }
}

pub(super) async fn intake(
    state: &Arc<ServerState>,
    caller: &UserAPIKeyAuth,
    synthetic: &SyntheticMcpRequest,
) -> Result<IntakeCaller, SamplingCallError> {
    let request =
        chat_request(state, caller, synthetic).map_err(|error| Failed(error.to_string()))?;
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
        return Propagated(Box::new(exception(error.to_string(), status)));
    }
    Failed(error.to_string())
}
