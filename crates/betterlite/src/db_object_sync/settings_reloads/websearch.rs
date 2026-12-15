use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::PreRequestHook;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object as RequestObject;
use betterlite_prompts::arguments::json::Object as HookObject;
use betterlite_server::proxy_logging::state::callbacks::add_proxy_callbacks;
use betterlite_server::proxy_logging::state::{ProxyCallbackSource, ProxyLogging};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback,
    RequestHooks, StreamingHooks,
};
use betterlite_server_ops::db_settings_reload::ports::WebsearchInterception;
use betterlite_websearch::websearch_request_hooks::WebSearchInterceptionLogger;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;

pub struct WebsearchCallbacks {
    pub(super) logger: Arc<RwLock<Option<WebSearchInterceptionLogger>>>,
}

impl WebsearchCallbacks {
    #[must_use]
    pub fn new(logging: &ProxyLogging) -> Self {
        let logger = Arc::new(RwLock::new(None));
        add_proxy_callbacks(
            logging,
            Arc::new(Self {
                logger: Arc::clone(&logger),
            }),
        );
        Self { logger }
    }
}

impl WebsearchInterception for WebsearchCallbacks {
    fn is_registered(&self) -> bool {
        self.logger
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn apply(&self, params: Option<&WebsearchParams>) {
        *self.logger.write().unwrap_or_else(PoisonError::into_inner) =
            params.cloned().map(WebSearchInterceptionLogger::from);
    }
}

impl ProxyCallbackSource for WebsearchCallbacks {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let current = self
            .logger
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Box::pin(async move {
            let Some(logger) = current else {
                return Vec::new();
            };
            let callback: Arc<dyn ProxyCallback> = Arc::new(WebSearchCallback { logger });
            vec![callback]
        })
    }
}

#[async_trait]
impl PreRequestHook for WebsearchCallbacks {
    fn callback_name(&self) -> &'static str {
        "WebSearchInterceptionLogger"
    }

    async fn pre_request(
        &self,
        _model: &str,
        _messages: &[DecisionJson],
        kwargs: &mut IndexMap<String, DecisionJson>,
    ) -> Result<Option<IndexMap<String, DecisionJson>>, MessagesExecuteError> {
        let current = self
            .logger
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(logger) = current else {
            return Ok(None);
        };
        let input: HookObject = serde_json::to_value(DecisionJson::Object(kwargs.clone()))
            .and_then(serde_json::from_value)
            .map_err(|source| conversion_failure(&source))?;
        let Some(output) = logger.async_pre_request_hook(&input).map_err(|source| {
            MessagesExecuteError::Raised(Box::new(RaisedException {
                class: "BadRequestError".to_owned(),
                message: source.to_string(),
                status: Some(400_u16),
                kind: None,
                param: None,
                code: None,
            }))
        })?
        else {
            return Ok(None);
        };
        let converted: IndexMap<String, DecisionJson> = serde_json::to_value(output)
            .and_then(serde_json::from_value)
            .map_err(|source| conversion_failure(&source))?;
        Ok(Some(converted))
    }
}

fn conversion_failure(source: &serde_json::Error) -> MessagesExecuteError {
    MessagesExecuteError::Raised(Box::new(RaisedException {
        class: "Exception".to_owned(),
        message: source.to_string(),
        status: None,
        kind: None,
        param: None,
        code: None,
    }))
}

struct WebSearchCallback {
    logger: WebSearchInterceptionLogger,
}

#[async_trait]
impl ProxyCallback for WebSearchCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    async fn pre_call(
        &self,
        _principal: &UserAPIKeyAuth,
        data: &mut RequestObject,
        call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        if matches!(
            call_type,
            CallType::AnthropicMessages | CallType::AanthropicMessages
        ) {
            return Ok(PreCallReturn::Unchanged);
        }
        if !data.contains_key("tools") {
            return Ok(PreCallReturn::Unchanged);
        }
        let input: HookObject = serde_json::from_value(JsonValue::Object(data.clone()))
            .map_err(|source| ProxyHookError::Other(source.to_string()))?;
        let rewritten = self
            .logger
            .async_pre_call_deployment_hook(&input, Some(call_type))
            .map_err(|source| ProxyHookError::Http {
                status: 400,
                detail: source.to_string(),
            })?;
        let Some(output) = rewritten else {
            return Ok(PreCallReturn::Unchanged);
        };
        let request = serde_json::to_value(output)
            .and_then(serde_json::from_value)
            .map_err(|source| ProxyHookError::Other(source.to_string()))?;
        Ok(PreCallReturn::Data(request))
    }

    fn class_name(&self) -> &'static str {
        "WebSearchInterceptionLogger"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
}
