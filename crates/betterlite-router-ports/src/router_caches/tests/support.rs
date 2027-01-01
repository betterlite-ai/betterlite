use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_router::cooldown_decisions::failure::{ErrorStatus, FailureClass, FailureFacts};
use betterlite_router::cooldown_policy::error::CooldownPolicyError;
use betterlite_router::cooldown_policy::service::{CooldownAttempt, CooldownSource};
use betterlite_router::routing_value_store::Clock;

use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;
use crate::router_caches::RouterCaches;

pub(super) const CONFIG: &str = "model_list:
  - model_name: g
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: dep-1}
  - model_name: g
    litellm_params: {model: openai/gpt-4o-mini}
    model_info: {id: dep-2}
router_settings:
  cooldown_time: 30
";

pub(super) fn load(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the fixture config loads")
}

pub(super) fn config() -> Config {
    load(CONFIG)
}

pub(super) fn clock() -> Clock {
    Arc::new(|| 0.0_f64)
}

pub(super) fn router(config: &Config) -> Arc<ProxyRouter> {
    Arc::new(
        ProxyRouter::build(RouterParts::from_config(
            config,
            false,
            RouterConstruction::default(),
        ))
        .expect("the fixture router builds"),
    )
}

pub(super) fn caches(config: &Config) -> RouterCaches {
    RouterCaches::new(config, None, clock()).expect("the router caches build")
}

// the cooldown future is boxed, so the test's coroutine layout does not recurse through the service's await chain
pub(super) fn cool_rate_limited<'caches>(
    caches: &'caches RouterCaches,
    router: &ProxyRouter,
) -> Pin<Box<dyn Future<Output = Result<bool, CooldownPolicyError>> + Send + 'caches>> {
    let failure = FailureFacts {
        class: FailureClass::RateLimit,
        status: ErrorStatus::Code(429),
        advisor_orchestration: false,
        background_response_cost_poll: false,
        wrapped_exception: None,
        caller_timeout: None,
    };
    let attempt = CooldownAttempt {
        deployment_id: "dep-1",
        failure: &failure,
        exception: "rate limited",
        header_retry_after: None,
        requested_model_group: None,
    };
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let lookup = router.catalog_queries(&snapshot, &indexes).lookup;
    Box::pin(
        caches
            .cooldowns
            .cool_deployment(&lookup, CooldownSource::Callback(&attempt)),
    )
}
