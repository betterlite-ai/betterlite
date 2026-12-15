use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as RequestObject;
use betterlite_prompts::arguments::json::{Json, Object as HookObject};
use betterlite_server::proxy_logging::state::callbacks::add_proxy_callbacks;
use betterlite_server::proxy_logging::state::{ProxyCallbackSource, ProxyLogging};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback,
    RequestHooks, StreamingHooks,
};
use betterlite_server_ops::db_settings_reload::ports::WebsearchInterception;
use betterlite_websearch::websearch_request_hooks::provider::deployment_provider;
use betterlite_websearch::websearch_request_hooks::{WebSearchError, WebSearchInterceptionLogger};
use futures_util::future::BoxFuture;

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
        if !data.contains_key("tools") {
            return Ok(PreCallReturn::Unchanged);
        }
        let input: HookObject = serde_json::from_value(JsonValue::Object(data.clone()))
            .map_err(|source| ProxyHookError::Other(source.to_string()))?;
        let rewritten = if matches!(
            call_type,
            CallType::AnthropicMessages | CallType::AanthropicMessages
        ) {
            self.messages(input)
        } else {
            self.logger
                .async_pre_call_deployment_hook(&input, Some(call_type))
        }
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

impl WebSearchCallback {
    fn messages(&self, mut input: HookObject) -> Result<Option<HookObject>, WebSearchError> {
        let Some(provider) = deployment_provider(&input)? else {
            return self.logger.async_pre_request_hook(&input);
        };
        // The Messages hook expects the resolved deployment provider in litellm_params.
        let key = "litellm_params";
        let mut params = HookObject::new();
        params.insert("custom_llm_provider".to_owned(), Json::Text(provider));
        let original = input.insert(key.to_owned(), Json::Object(params));
        let Some(mut output) = self.logger.async_pre_request_hook(&input)? else {
            return Ok(None);
        };
        if let Some(value) = original {
            output.insert(key.to_owned(), value);
        } else {
            output.shift_remove(key);
        }
        Ok(Some(output))
    }
}
