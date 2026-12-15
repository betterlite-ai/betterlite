use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server::proxy_logging::state::callbacks::add_proxy_callbacks;
use betterlite_server::proxy_logging::state::{ProxyCallbackSource, ProxyLogging};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HeadersContext, HookOverrides, PostCallHooks, PreCallReturn,
    ProxyCallback, RequestHooks, StreamingHooks,
};
use betterlite_server_ops::db_settings_reload::ports::{
    SemanticFilterConfig, SemanticFilterReload,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    ContextWindowError, SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
};
use futures_util::future::BoxFuture;

struct HeldHook {
    hook: Arc<SemanticToolFilterHook>,
    ready: bool,
}

pub struct SemanticFilterSlotReload {
    held: Arc<RwLock<Option<HeldHook>>>,
}

impl SemanticFilterSlotReload {
    #[must_use]
    pub fn new(logging: &ProxyLogging) -> Self {
        let held = Arc::new(RwLock::new(None));
        add_proxy_callbacks(
            logging,
            Arc::new(SemanticFilterSource {
                held: Arc::clone(&held),
            }),
        );
        Self { held }
    }

    // The reload port asks synchronously, but authenticated requests can populate the index after startup.
    pub(super) async fn refresh_readiness(&self) {
        let current = self
            .held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|held| Arc::clone(&held.hook));
        if let Some(hook) = current {
            let ready = hook.index.is_ready().await;
            let mut slot = self.held.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(held) = slot.as_mut()
                && Arc::ptr_eq(&held.hook, &hook)
            {
                held.ready = ready;
            }
        }
    }
}

#[async_trait]
impl SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> for SemanticFilterSlotReload {
    fn is_ready(&self) -> bool {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|held| held.ready)
    }

    async fn rebuild(
        &self,
        config: &SemanticFilterConfig,
        router: Option<&Arc<dyn SemanticFilterRuntime>>,
    ) -> bool {
        *self.held.write().unwrap_or_else(PoisonError::into_inner) = None;
        if !config.enabled {
            return false;
        }
        let tool_config = SemanticToolFilterConfig {
            enabled: Some(true),
            embedding_model: config.embedding_model.clone(),
            top_k: config.top_k,
            similarity_threshold: config.similarity_threshold,
        };
        let Some(hook) =
            SemanticToolFilterHook::initialize_from_config(Some(&tool_config), router).await
        else {
            return false;
        };
        let ready = hook.index.is_ready().await;
        *self.held.write().unwrap_or_else(PoisonError::into_inner) = Some(HeldHook { hook, ready });
        true
    }
}

struct SemanticFilterSource {
    held: Arc<RwLock<Option<HeldHook>>>,
}

impl ProxyCallbackSource for SemanticFilterSource {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let hook = self
            .held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|held| Arc::clone(&held.hook));
        Box::pin(async move {
            let Some(callback_hook) = hook else {
                return Vec::new();
            };
            let callback: Arc<dyn ProxyCallback> = Arc::new(SemanticFilterCallback {
                hook: callback_hook,
            });
            vec![callback]
        })
    }
}

struct SemanticFilterCallback {
    hook: Arc<SemanticToolFilterHook>,
}

#[async_trait]
impl ProxyCallback for SemanticFilterCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks {
                response_headers: true,
                accepts_call_info: false,
            },
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &'static str {
        "SemanticToolFilterHook"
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

    async fn pre_call(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        self.hook
            .pre_call(user_api_key_dict, data, call_type)
            .await
            .map_err(context_window_error)?;
        Ok(PreCallReturn::Unchanged)
    }

    async fn response_headers(
        &self,
        data: &JsonMap,
        _user_api_key_dict: &UserAPIKeyAuth,
        _response: &JsonValue,
        _context: &HeadersContext<'_>,
    ) -> Result<BTreeMap<String, String>, ProxyHookError> {
        Ok(SemanticToolFilterHook::response_headers(data))
    }
}

pub(super) fn context_window_error(error: ContextWindowError) -> ProxyHookError {
    let mut detail = JsonMap::new();
    detail.insert("error".to_owned(), JsonValue::String(error.message));
    ProxyHookError::Http {
        status: 400,
        detail: JsonValue::Object(detail).to_string(),
    }
}
