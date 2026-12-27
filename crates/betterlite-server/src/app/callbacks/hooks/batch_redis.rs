mod remote;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, cache_from_json};
use betterlite_cache::handler::retrieve::ReplacedRead;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_limit_counters::records::EpochClock;
use betterlite_core::api::batch_precall::BatchPrecallError;
use betterlite_core::api::batch_precall::cache::BatchRedisCache;
use betterlite_core::api::batch_precall::fields::principal_text;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use self::remote::ResponseCacheRemote;
use crate::app::inference::response_cache::step::epoch_now;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::proxy_logging::v3_limiter::batch::log_diagnostics;
use crate::proxy_logging::v3_limiter::batch::ports::{LimiterPortError, principal_from_auth};
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use crate::state::ServerState;

const CLASS_NAME: &str = "_PROXY_BatchRedisRequests";
const METADATA: &str = "metadata";
const WARM_FAILED: &str = "the batch_redis_requests pre-call warm-up failed";

// _PROXY_BatchRedisRequests over the proxy's user_api_key_cache memory and litellm.cache
pub struct BatchRedisHook {
    memory: UsageCachePorts,
    remote: ResponseCacheRemote,
    clock: EpochClock,
    // in_memory_cache stays None until the first pre-call hook sets it, so the replaced read misses until then
    pre_called: AtomicBool,
}

#[derive(Debug, thiserror::Error)]
enum WarmInputError {
    #[error("the caller could not be read: {0}")]
    Caller(#[from] LimiterPortError),
    #[error("the caller's api_key could not be read: {0}")]
    ApiKey(#[from] BatchPrecallError),
    #[error("the request metadata could not be converted: {0}")]
    Metadata(#[from] serde_json::Error),
}

impl BatchRedisHook {
    // the constructor's patch: the response cache that exists now gets this hook's read
    #[must_use]
    pub fn build(state: &ServerState) -> Arc<Self> {
        let shared = &state.shared;
        let memory = Arc::clone(shared.auth_cache.in_memory_cache_for(""));
        let settings = DualCacheSettings::from_environment(&shared.environment);
        let hook = Arc::new(Self {
            // the hook only reads and writes the memory tier, so a dual cache over it needs no Redis
            memory: UsageCachePorts {
                cache: Arc::new(DualCache::new(memory, None, settings)),
            },
            remote: ResponseCacheRemote {
                slot: Arc::clone(&shared.response_cache),
            },
            clock: Arc::new(epoch_now),
            pre_called: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&hook);
        let read: Weak<dyn ReplacedRead> = weak;
        shared.response_cache.replace_read(read);
        hook
    }

    fn cache(&self) -> BatchRedisCache<'_, UsageCachePorts, ResponseCacheRemote> {
        BatchRedisCache {
            memory: &self.memory,
            remote: Some(&self.remote),
            verbose_stdout: false,
            clock: &self.clock,
            limits: ApiLimits::default(),
        }
    }

    // async_pre_call_hook's body: every failure but an HTTPException is logged and the call goes on
    async fn warm(
        &self,
        auth: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<(), ProxyHookError> {
        let (api_key, mut request) = match warm_inputs(auth, data) {
            Ok(inputs) => inputs,
            Err(error) => {
                tracing::error!(%error, "{WARM_FAILED}");
                return Ok(());
            }
        };
        let warmed = self
            .cache()
            .warm(api_key.as_deref(), call_type.name(), &mut request)
            .await;
        log_diagnostics(&warmed.diagnostics);
        if let Some(raised) = warmed.raised {
            let detail = http_detail(raised.detail)?;
            return Err(ProxyHookError::Http {
                status: raised.status,
                detail,
            });
        }
        if let Some(metadata) = request.shift_remove(METADATA) {
            match serde_json::to_value(metadata) {
                Ok(written) => {
                    data.insert(METADATA.to_owned(), written);
                }
                Err(error) => tracing::error!(%error, "{WARM_FAILED}"),
            }
        }
        Ok(())
    }
}

// the caller's hashed key, and a request holding only the metadata, the one field the warm-up writes
fn warm_inputs(
    auth: &UserAPIKeyAuth,
    data: &JsonMap,
) -> Result<(Option<String>, RequestData), WarmInputError> {
    let principal = principal_from_auth(auth)?;
    let api_key = principal_text(&principal, "api_key")?.map(str::to_owned);
    let mut request = RequestData::new();
    if let Some(metadata) = data.get(METADATA) {
        let converted: Json = serde_json::from_value(metadata.clone())?;
        request.insert(METADATA.to_owned(), converted);
    }
    Ok((api_key, request))
}

// HTTPException's detail as the proxy hook error carries it: text as it is, anything else as its JSON
fn http_detail(detail: Json) -> Result<String, ProxyHookError> {
    match detail {
        Json::Text(text) => Ok(text),
        structured @ (Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::List(_)
        | Json::Object(_)) => serde_json::to_string(&structured)
            .map_err(|error| ProxyHookError::Other(error.to_string())),
    }
}

#[async_trait]
impl ProxyCallback for BatchRedisHook {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks
    }

    fn class_name(&self) -> &'static str {
        CLASS_NAME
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
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        // self.in_memory_cache = cache.in_memory_cache runs before anything in the hook can fail
        self.pre_called.store(true, Ordering::SeqCst);
        self.warm(user_api_key_dict, data, call_type).await?;
        Ok(PreCallReturn::Unchanged)
    }
}

// the replaced async_get_cache: memory first, then the response cache warmed back for a minute
#[async_trait]
impl ReplacedRead for BatchRedisHook {
    async fn read(&self, cache_key: &str, max_age: Option<i64>) -> Option<CacheValue> {
        if !self.pre_called.load(Ordering::SeqCst) {
            return None;
        }
        let found = self.cache().read(cache_key, max_age).await?;
        cache_from_json(&found).ok()
    }
}
