mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::observation_parsing::ObservedCacheParser;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_logging::cache_observer::logger::PromptCacheLogger;
use betterlite_logging::cache_observer::observer::PromptCacheObserver;
use betterlite_logging::cache_observer::{ObservationCache, ObservationParser};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_models::decisions::Json;

use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback, RequestHooks,
    StreamingHooks,
};

const INERT_OVERRIDES: HookOverrides = HookOverrides {
    apply_guardrail: false,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: false,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: false,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: false,
    },
};

// prompt_cache_prediction is a logger only in LiteLLM; the inert proxy hook carries its name beside that logger
pub struct PromptCacheHook {
    logger: PromptCacheLogger,
}

// the internal usage cache the prompt cache observer and cache-aware routing both read
pub(crate) struct UsageObservationCache {
    pub(crate) cache: Arc<DualCache<LocalMemoryOps>>,
}

#[async_trait]
impl ObservationCache for UsageObservationCache {
    async fn get(&self, key: &str) -> Option<Json> {
        self.cache.async_get_cache(key, false).await
    }

    async fn set(&self, key: &str, value: &Json, ttl_seconds: f64, local_only: bool) {
        let options = CacheOptions {
            ttl: Some(ttl_seconds),
            local_only,
            refresh_ttl: false,
        };
        self.cache.async_set_cache(key, value, options).await;
    }

    fn has_redis(&self) -> bool {
        match self.cache.redis_cache.read() {
            Ok(guard) => guard.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        }
    }
}

#[must_use]
pub fn prompt_cache_hook(usage_cache: Arc<DualCache<LocalMemoryOps>>) -> PromptCacheHook {
    let cache: Arc<dyn ObservationCache> = Arc::new(UsageObservationCache { cache: usage_cache });
    let parser: Arc<dyn ObservationParser> = Arc::new(ObservedCacheParser);
    let observer = Arc::new(PromptCacheObserver::new(cache, parser));
    PromptCacheHook {
        logger: PromptCacheLogger { observer },
    }
}

#[async_trait]
impl ProxyCallback for PromptCacheHook {
    // HookOverrides::default() is this same all-false value, so a body mutant returns the same struct
    #[cfg_attr(test, mutants::skip)]
    fn overrides(&self) -> HookOverrides {
        INERT_OVERRIDES
    }

    fn class_name(&self) -> &str {
        self.logger.callback_name()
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

#[async_trait]
impl CallbackLogger for PromptCacheHook {
    fn callback_name(&self) -> &str {
        self.logger.callback_name()
    }

    // the logger always reads call details, so returning true is indistinguishable from the delegation
    #[cfg_attr(test, mutants::skip)]
    fn reads_call_details(&self) -> bool {
        self.logger.reads_call_details()
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.logger.async_log_success_call(event, call).await
    }
}
