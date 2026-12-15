use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_server::proxy_logging::state::callbacks::add_proxy_callbacks;
use betterlite_server::proxy_logging::state::{ProxyCallbackSource, ProxyLogging};
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, ProxyCallback,
};
use betterlite_server_ops::db_settings_reload::ports::WebsearchInterception;
use futures_util::future::BoxFuture;

#[derive(Default)]
pub(super) struct WebsearchState {
    pub(super) params: RwLock<Option<WebsearchParams>>,
}

pub(super) struct WebsearchCallbacks {
    pub(super) state: Arc<WebsearchState>,
}

impl WebsearchCallbacks {
    #[must_use]
    pub(super) fn new(logging: &ProxyLogging) -> Self {
        let state = Arc::new(WebsearchState::default());
        add_proxy_callbacks(
            logging,
            Arc::new(WebsearchSource {
                state: Arc::clone(&state),
            }),
        );
        Self { state }
    }
}

impl WebsearchInterception for WebsearchCallbacks {
    fn is_registered(&self) -> bool {
        self.state
            .params
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn apply(&self, params: Option<&WebsearchParams>) {
        *self
            .state
            .params
            .write()
            .unwrap_or_else(PoisonError::into_inner) = params.cloned();
    }
}

struct WebsearchSource {
    state: Arc<WebsearchState>,
}

impl ProxyCallbackSource for WebsearchSource {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let registered = self
            .state
            .params
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        Box::pin(async move {
            if registered {
                let callback: Arc<dyn ProxyCallback> = Arc::new(WebSearchCallback);
                vec![callback]
            } else {
                Vec::new()
            }
        })
    }
}

struct WebSearchCallback;

impl ProxyCallback for WebSearchCallback {
    // HookOverrides::default() and Default::default() return the same empty override set
    #[cfg_attr(test, mutants::skip)]
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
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
