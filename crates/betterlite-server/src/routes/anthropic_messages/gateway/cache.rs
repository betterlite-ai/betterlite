use std::sync::Arc;

use betterlite_config::sections::prompt_cache_accounting::{Settings, ttl_from_setting};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_provider::anthropic_dispatch::gateway::runtime::LiveCostMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::cache::CacheInjection;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use super::host::GatewayHost;

pub(super) struct GatewayCache {
    pub(super) startup: Settings,
    pub(super) overrides: Arc<RuntimeOverrides>,
    // the snapshot's alias-expanded map, whose case-folded key index lives until the next swap
    pub(super) cost: Arc<LiveCostMap>,
}

impl GatewayCache {
    fn policy(&self) -> Settings {
        let enabled = self
            .overrides
            .get("enable_anthropic_prompt_caching")
            .filter(|value| !value.is_null())
            .map_or(self.startup.enabled, |value| value.as_bool() == Some(true));
        // Deleting the field stores null, clearing even an environment-provided TTL.
        let ttl = self
            .overrides
            .get("anthropic_prompt_caching_ttl")
            .map_or(self.startup.ttl, |value| {
                value.as_str().and_then(ttl_from_setting)
            });
        Settings { enabled, ttl }
    }
}

impl CacheControlHook for GatewayHost {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        CacheInjection {
            host: &self.anthropic,
            keys: &self.cache.cost.keys,
            settings: self.cache.policy(),
        }
        .maybe_inject_cache_control(request)
    }
}
