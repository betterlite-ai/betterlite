pub mod prompts;

use std::sync::Arc;

use crate::app::callbacks::telemetry::{self, ManagementTelemetry};
use crate::state::shared::Shared;
use betterlite_config::types::Config;

// the callback logger owner fills this slot; B110 replaces the telemetry build with the catalog runtime
pub struct Slot {
    pub(crate) management: Option<Arc<ManagementTelemetry>>,
    pub(crate) otel_v2_enabled: bool,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let otel_v2_enabled = telemetry::otel_v2_enabled(&shared.environment);
        let management = telemetry::management_transport(
            config,
            &shared.environment,
            &shared.client.policy,
            otel_v2_enabled,
        )
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the management span transport is unavailable");
            None
        });
        Self {
            management,
            otel_v2_enabled,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use betterlite_config::loader::ConfigLoader;
    use betterlite_config::proxy::ProxyPolicy;
    use betterlite_config::types::Config;

    use crate::app::callbacks::telemetry;

    const OTEL_CALLBACK: &str = "litellm_settings:\n  callbacks: [\"otel\"]\n";

    fn config(source: &str) -> Config {
        let lookup = BTreeMap::<String, String>::new();
        let loader = ConfigLoader { lookup };
        loader.load(source).expect("the callback config loads")
    }

    fn policy() -> Arc<ProxyPolicy> {
        let primary = BTreeMap::new();
        let fallback = BTreeMap::new();
        Arc::new(ProxyPolicy {
            no_proxy: String::new(),
            primary,
            fallback,
            warnings: Vec::new(),
        })
    }

    #[test]
    fn v2_flag_reads_the_environment() {
        let enabled = BTreeMap::from([(String::from("LITELLM_OTEL_V2"), String::from("true"))]);
        assert!(telemetry::otel_v2_enabled(&enabled));
        let absent = BTreeMap::<String, String>::new();
        assert!(!telemetry::otel_v2_enabled(&absent));
        let broken = BTreeMap::from([(String::from("LITELLM_OTEL_V2"), String::from("maybe"))]);
        assert!(!telemetry::otel_v2_enabled(&broken));
    }

    #[test]
    fn otel_listed_builds_transport() {
        let environment = BTreeMap::<String, String>::new();
        let proxy = policy();
        let transport =
            telemetry::management_transport(&config(OTEL_CALLBACK), &environment, &proxy, false)
                .expect("the management transport builds");
        assert!(transport.is_some());
    }

    #[test]
    fn absent_without_otel_callback() {
        let environment = BTreeMap::<String, String>::new();
        let proxy = policy();
        let transport = telemetry::management_transport(&config(""), &environment, &proxy, false)
            .expect("the management transport resolves");
        assert!(transport.is_none());
    }

    #[test]
    fn absent_under_otel_v2() {
        let environment = BTreeMap::<String, String>::new();
        let proxy = policy();
        let transport =
            telemetry::management_transport(&config(OTEL_CALLBACK), &environment, &proxy, true)
                .expect("the management transport resolves");
        assert!(transport.is_none());
    }
}
