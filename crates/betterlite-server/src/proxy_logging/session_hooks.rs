use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::session_budget::SessionBudgetHandler;
use betterlite_auth::session_budget::settings::{
    DEFAULT_TTL_SECONDS, TTL_VARIABLE, session_budget_ttl,
};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::sensitive_data_routing::SensitiveDataRoutingHandler;
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

mod budget_cache;
mod budget_hook;
pub(crate) mod fields;
pub(crate) mod router_ports;
mod routing_cache;
mod routing_hook;
mod tests;

use self::budget_cache::UsageSessionBudgetCache;
use self::router_ports::{HandleDeploymentSnapshot, HandleProviderResolution};
use self::routing_cache::UsageSensitiveRoutingCache;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use crate::proxy_router::handle::RouterHandle;

const LOCAL_CACHE_KEY_LIMIT: usize = 1_024_usize;
const LOCAL_CACHE_KEY_PREFIX: &str = "session-hook-local:";

// _PROXY_MaxBudgetPerSessionHandler: one object serves the pre-call check and the success logger, so both reach the same counter.
pub struct SessionBudgetHook {
    handler: SessionBudgetHandler<UsageSessionBudgetCache>,
    agents: Arc<AgentRegistry>,
    deployments: HandleDeploymentSnapshot,
}

// _PROXY_SensitiveDataRoutingHandler: pre-call reads the override that set_session_routing writes.
pub struct SensitiveRoutingHook {
    handler: SensitiveDataRoutingHandler<UsageSensitiveRoutingCache>,
}

pub struct SessionHookInputs {
    pub usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub router: Arc<RouterHandle>,
    pub agents: Arc<AgentRegistry>,
    pub environment: Arc<dyn EnvironmentLookup>,
    pub sensitive_data_routing: SensitiveRoutingSettings,
}

pub struct SessionHooks {
    pub session_budget: Arc<SessionBudgetHook>,
    pub sensitive_routing: Arc<SensitiveRoutingHook>,
}

#[must_use]
pub fn session_hooks(inputs: SessionHookInputs) -> SessionHooks {
    let SessionHookInputs {
        usage_cache,
        router,
        agents,
        environment,
        sensitive_data_routing,
    } = inputs;
    let session_budget = Arc::new(budget_hook(
        Arc::clone(&usage_cache),
        router,
        agents,
        environment.as_ref(),
    ));
    let sensitive_routing = Arc::new(SensitiveRoutingHook {
        handler: SensitiveDataRoutingHandler {
            internal_usage_cache: UsageSensitiveRoutingCache { cache: usage_cache },
            ttl_seconds: sensitive_data_routing.ttl_seconds,
        },
    });
    SessionHooks {
        session_budget,
        sensitive_routing,
    }
}

fn budget_hook(
    usage_cache: Arc<DualCache<LocalMemoryOps>>,
    router: Arc<RouterHandle>,
    agents: Arc<AgentRegistry>,
    environment: &dyn EnvironmentLookup,
) -> SessionBudgetHook {
    let ttl = budget_ttl(environment.lookup(TTL_VARIABLE).as_deref());
    let resolver = HandleProviderResolution {
        router: Arc::clone(&router),
    };
    let handler = SessionBudgetHandler::new(
        UsageSessionBudgetCache {
            cache: usage_cache,
            local_lock: Mutex::new(()),
        },
        ttl,
        Box::new(resolver),
    );
    SessionBudgetHook {
        handler,
        agents,
        deployments: HandleDeploymentSnapshot { router },
    }
}

fn budget_ttl(raw: Option<&str>) -> Duration {
    match session_budget_ttl(raw) {
        Ok(ttl) => ttl,
        Err(error) => {
            tracing::warn!(
                error = %error,
                default_seconds = DEFAULT_TTL_SECONDS,
                "MaxBudgetPerSessionHandler: LITELLM_MAX_BUDGET_PER_SESSION_TTL is not a valid TTL, using the default"
            );
            Duration::from_secs(DEFAULT_TTL_SECONDS)
        }
    }
}

const PRE_CALL_OVERRIDES: HookOverrides = HookOverrides {
    apply_guardrail: false,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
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

fn redis_tier(cache: &DualCache<LocalMemoryOps>) -> Option<Arc<RedisCache>> {
    match cache.redis_cache.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

// LocalTtlCache silently drops keys longer than 1024 bytes, so the local tier hashes oversized keys while Redis keeps the original.
pub(super) fn local_cache_key(key: &str) -> Cow<'_, str> {
    if key.len() <= LOCAL_CACHE_KEY_LIMIT {
        return Cow::Borrowed(key);
    }
    let digest = Sha256::digest(key.as_bytes());
    let encoded = hex::encode(digest);
    Cow::Owned(format!("{LOCAL_CACHE_KEY_PREFIX}{encoded}"))
}

// the in-memory tier decodes stored text through JSON, so a bare string is written as a JSON string and reads back verbatim
pub(super) fn json_quoted(text: &str) -> String {
    match serde_json::to_string(text) {
        Ok(quoted) => quoted,
        Err(_error) => text.to_owned(),
    }
}
