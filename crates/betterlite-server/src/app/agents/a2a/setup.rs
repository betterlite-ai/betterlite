use std::collections::BTreeMap;
use std::convert::Infallible;
use std::mem;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_a2a::send_params::build_message_send_params;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_http::user_url::validate::{Resolve, UrlValidator, UserUrlPolicySource};
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, AppAuth, HopAuth, resolve_backend_auth,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_proxy::agent_endpoints::a2a_forwarding::validate_push_url;
use betterlite_redis::request_batch::lock;
use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use betterlite_server_management::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use betterlite_server_mcp::agent_endpoints::a2a_routes::card::stored_field;
use betterlite_server_mcp::agent_endpoints::a2a_routes::forward::{
    PUSH_CONFIG_SET, converted_params,
};
use betterlite_server_mcp::agent_endpoints::a2a_routes::headers::lowercase_headers;
use betterlite_server_mcp::agent_endpoints::a2a_routes::served::{served_version, wire_method};
use opentelemetry::Context;
use secrecy::{ExposeSecretMut as _, SecretBox};
use tokio::sync::OnceCell;

use crate::app::inference::shared_stream_ports::PerStreamHooks;
use crate::app::pass_through::IntakeDone;
use crate::routes::chat::call_hooks::failure::exception;

// B8589's backend ports take no request, so the mount scopes the resolved headers to one handler.
#[derive(Default)]
pub(super) struct Setup {
    pub(super) agent: Mutex<Option<AgentResponse>>,
    headers: Mutex<Option<SecretBox<HeaderPairs>>>,
    rechecks: AtomicUsize,
    intake: OnceCell<IntakeDone>,
    pub(super) admitted: Arc<OnceCell<(String, UserAPIKeyAuth)>>,
}

pub(super) struct SetupDeadline<App, Hop, Dns> {
    pub(super) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(super) app: App,
    pub(super) hop: Hop,
    pub(super) urls: UrlValidator<Dns>,
    pub(super) hooks: Arc<PerStreamHooks>,
}

type Input<'call> = PreCallInput<'call, UserAPIKeyAuth>;

impl<App: AppAuth, Hop: HopAuth, Dns: Resolve> SetupDeadline<App, Hop, Dns> {
    async fn prepare(&self, setup: &Setup, input: &Input<'_>) -> Result<usize, PreCallFailure> {
        let internal = |message| PreCallFailure::Proxy(Box::new(exception(message, 500)));
        let found = lock(&setup.agent).take();
        let Some(agent) = found else {
            return Err(internal("A2A agent lookup missing".to_owned()));
        };
        let empty = BTreeMap::new();
        let stored = agent.litellm_params.as_ref().unwrap_or(&empty);
        let params = stored_field::<Infallible>(stored, "litellm_params")
            .map_err(|error| internal(error.to_string()))?;
        let provider = params.get("custom_llm_provider");
        let name = provider.and_then(AgentJson::as_str);
        let auth = resolve_backend_auth(&self.app, &self.hop, &params, name).await;
        let credentials = auth.map_err(|error| internal(error.to_string()))?;
        *lock(&setup.headers) = credentials.map(|pairs| SecretBox::new(Box::new(pairs)));
        let raw = input.data.get("method").and_then(AgentJson::as_str);
        let method = raw.unwrap_or_default();
        let values = input.data.get("params").unwrap_or(&AgentJson::Null);
        let card = stored_field::<Infallible>(&agent.agent_card_params, "agent_card_params")
            .map_err(|error| internal(error.to_string()))?;
        let url = matches!(card.get("url"), Some(AgentJson::String(value)) if !value.is_empty());
        match wire_method(method).unwrap_or(method) {
            "message/stream" if build_message_send_params(values).is_ok() => {
                self.hooks.prepare().await
            }
            "tasks/resubscribe" if url => self.hooks.prepare().await,
            PUSH_CONFIG_SET if url && input.data.contains_key("params") => {
                let headers = lowercase_headers(&input.request.headers);
                let served = served_version(&card, Some(method), &headers);
                let converted = converted_params(values.clone(), served, PUSH_CONFIG_SET);
                return self.validate_push(&converted).await;
            }
            _ => {}
        }
        Ok(0)
    }

    // Validate before admission. B8589 independently checks the same targets at dispatch.
    async fn validate_push(&self, params: &AgentJson) -> Result<usize, PreCallFailure> {
        let invalid = |message: &str| PreCallFailure::Http {
            status: 400,
            detail: AgentJson::String(message.to_owned()),
        };
        let nested = params.get("pushNotificationConfig");
        if !params.is_object() {
            return Err(invalid("params must be an object"));
        }
        if nested.is_some_and(|config| !config.is_object()) {
            return Err(invalid("pushNotificationConfig must be an object"));
        }
        let nested_url = nested.and_then(|config| config.get("url"));
        let targets = [params.get("url"), nested_url];
        let mut count = 0_usize;
        for value in targets.into_iter().flatten() {
            if !is_truthy(Some(value)) {
                continue;
            }
            let Some(url) = value.as_str() else {
                return Err(invalid("Push notification URL must be a string"));
            };
            validate_push_url(&self.urls, url)
                .await
                .map_err(|error| invalid(&error.to_string()))?;
            count = count.saturating_add(1);
        }
        Ok(count)
    }
}

#[async_trait]
impl<App: AppAuth + Send, Hop: HopAuth + Send, Dns: Resolve> PreCall<UserAPIKeyAuth>
    for SetupDeadline<App, Hop, Dns>
{
    async fn pre_call(&self, input: Input<'_>) -> Result<PreCallOutput, PreCallError> {
        let context = Context::current();
        let Some(setup) = context.get::<Setup>() else {
            let error = exception("Missing A2A setup".to_owned(), 500);
            let failure = PreCallFailure::Proxy(Box::new(error));
            let data = input.data;
            return Err(PreCallError { failure, data });
        };
        let checks = match self.prepare(setup, &input).await {
            Ok(count) => count,
            Err(failure) => {
                let data = input.data;
                return Err(PreCallError { failure, data });
            }
        };
        let key = input.key;
        let intake = input.request.extensions.get::<IntakeDone>();
        let prepared = self.step.pre_call(input).await?;
        if let Some(AgentJson::String(id)) = prepared.data.get("litellm_call_id") {
            let _armed = setup.admitted.set((id.clone(), key.clone()));
        }
        if let Some(done) = intake {
            if checks == 0 {
                done.0.notify_one();
            } else {
                setup.rechecks.store(checks, Ordering::Release);
                let _stored = setup.intake.set(done.clone());
            }
        }
        Ok(prepared)
    }
}

pub(crate) struct Backend;

fn take_headers() -> Option<HeaderPairs> {
    let context = Context::current();
    let setup = context.get::<Setup>()?;
    let mut headers = lock(&setup.headers).take()?;
    Some(mem::take(headers.expose_secret_mut()))
}

impl AppAuth for Backend {
    type Failure = Infallible;

    async fn resolve(&self, _params: &AgentParams) -> Result<Option<HeaderPairs>, Infallible> {
        Ok(take_headers())
    }
}

impl HopAuth for Backend {
    type Failure = Infallible;

    async fn resolve(
        &self,
        _params: &AgentParams,
        _provider: Option<&str>,
    ) -> Result<Option<HeaderPairs>, Infallible> {
        Ok(take_headers())
    }
}

pub(super) struct PushPolicy(pub(super) Vec<String>);

impl UserUrlPolicySource for PushPolicy {
    fn validation(&self) -> bool {
        true
    }

    fn allowed_hosts(&self) -> Vec<String> {
        if let Some(setup) = Context::current().get::<Setup>()
            && let Some(done) = setup.intake.get()
            && setup.rechecks.fetch_sub(1, Ordering::AcqRel) == 1
        {
            done.0.notify_one();
        }
        self.0.clone()
    }
}
