use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_a2a::version_convert::JsonObject;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_http::user_url::validate::UserUrlPolicySource;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, AppAuth, HopAuth,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use betterlite_server_management::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use betterlite_server_mcp::agent_endpoints::a2a_routes::forward::{
    PUSH_CONFIG_SET, converted_params,
};
use betterlite_server_mcp::agent_endpoints::a2a_routes::headers::lowercase_headers;
use betterlite_server_mcp::agent_endpoints::a2a_routes::served::{served_version, wire_method};
use opentelemetry::Context;
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;

use crate::app::pass_through::IntakeDone;
use crate::pre_call_step::step::HookLog;
use crate::routes::chat::call_hooks::failure::exception;

// The backend ports take no request. The mount scopes this state to the polls of one handler and its stream body.
#[derive(Default)]
pub(super) struct Setup {
    card: OnceCell<JsonObject>,
    dispatch: OnceCell<Dispatch>,
    pub(super) key: OnceCell<UserAPIKeyAuth>,
    pub(super) hook: HookLog,
    pub(super) call_id: OnceCell<String>,
    pub(super) deferred: OnceCell<()>,
    pub(super) logged: Mutex<Option<JoinHandle<()>>>,
}

struct Dispatch {
    remaining: AtomicUsize,
    intake: IntakeDone,
}

const PROTOCOL: &str = "protocolVersion";

pub(super) fn record_protocol(agent: &AgentResponse) {
    if let Some(setup) = Context::current().get::<Arc<Setup>>() {
        let mut card = JsonObject::new();
        if let Some(raw) = agent.agent_card_params.get(PROTOCOL)
            && let Ok(version) = serde_json::from_str::<AgentJson>(raw.get())
        {
            card.insert(PROTOCOL.to_owned(), version);
        }
        let _stored = setup.card.set(card);
    }
}

impl Setup {
    fn dispatch(card: &JsonObject, input: &PreCallInput<'_, UserAPIKeyAuth>) -> Option<Dispatch> {
        let intake = input.request.extensions.get::<IntakeDone>()?.clone();
        let method = input.data.get("method")?.as_str()?;
        let checks = match wire_method(method).unwrap_or(method) {
            // The response layer still has to prepare the generator before exposing the stream.
            "message/stream" | "tasks/resubscribe" => return None,
            PUSH_CONFIG_SET => Self::push_checks(card, input, method),
            _ => 0,
        };
        Some(Dispatch {
            remaining: AtomicUsize::new(checks.saturating_add(1)),
            intake,
        })
    }

    // Count the URLs B8589 checks after backend auth. A 1.0 request may fold two URLs into one.
    fn push_checks(
        card: &JsonObject,
        input: &PreCallInput<'_, UserAPIKeyAuth>,
        method: &str,
    ) -> usize {
        let Some(params) = input.data.get("params") else {
            return 0;
        };
        let headers = lowercase_headers(&input.request.headers);
        let served = served_version(card, Some(method), &headers);
        let converted = converted_params(params.clone(), served, PUSH_CONFIG_SET);
        let nested = converted.get("pushNotificationConfig");
        [
            converted.get("url"),
            nested.and_then(|config| config.get("url")),
        ]
        .into_iter()
        .filter(|url| is_truthy(*url))
        .count()
    }
}

pub(crate) struct SetupDeadline {
    pub(crate) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for SetupDeadline {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let context = Context::current();
        let Some((setup, card)) = context
            .get::<Arc<Setup>>()
            .and_then(|state| state.card.get().map(|card| (state, card)))
        else {
            let error = exception("Missing A2A setup".to_owned(), 500);
            let failure = PreCallFailure::Proxy(Box::new(error));
            let data = input.data;
            return Err(PreCallError { failure, data });
        };
        let _armed = setup.key.set(input.key.clone());
        if let Some(plan) = Setup::dispatch(card, &input) {
            let _stored = setup.dispatch.set(plan);
        }
        let prepared = self.step.pre_call(input).await?;
        let _recorded = setup.call_id.set(prepared.logging.litellm_call_id.clone());
        Ok(prepared)
    }
}

fn finished_step() {
    let context = Context::current();
    if let Some(dispatch) = context
        .get::<Arc<Setup>>()
        .and_then(|state| state.dispatch.get())
        && dispatch.remaining.fetch_sub(1, Ordering::AcqRel) == 1
    {
        dispatch.intake.0.notify_one();
    }
}

pub(crate) struct Backend<Auth>(pub(super) Auth);

impl<Auth: AppAuth> AppAuth for Backend<Auth> {
    type Failure = Auth::Failure;

    async fn resolve(
        &self,
        litellm_params: &AgentParams,
    ) -> Result<Option<HeaderPairs>, Self::Failure> {
        stepped(self.0.resolve(litellm_params)).await
    }
}

impl<Auth: HopAuth> HopAuth for Backend<Auth> {
    type Failure = Auth::Failure;

    async fn resolve(
        &self,
        litellm_params: &AgentParams,
        custom_llm_provider: Option<&str>,
    ) -> Result<Option<HeaderPairs>, Self::Failure> {
        stepped(self.0.resolve(litellm_params, custom_llm_provider)).await
    }
}

async fn stepped<Resolved, Failure>(resolved: Resolved) -> Result<Option<HeaderPairs>, Failure>
where
    Resolved: Future<Output = Result<Option<HeaderPairs>, Failure>> + Send,
{
    let headers = resolved.await?;
    finished_step();
    Ok(headers)
}

pub(super) struct PushPolicy(pub(super) Vec<String>);

impl UserUrlPolicySource for PushPolicy {
    fn validation(&self) -> bool {
        true
    }

    fn allowed_hosts(&self) -> Vec<String> {
        // UrlValidator consults the policy after DNS. The address check and dispatch then run in this same poll.
        finished_step();
        self.0.clone()
    }
}
