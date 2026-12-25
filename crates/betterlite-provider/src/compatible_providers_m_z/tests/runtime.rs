#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;

use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

#[tokio::test]
async fn runtime_carries_loaded_settings() {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("litellm_settings:\n  maritalk_key: fixture-maritalk\n  ovhcloud_key: fixture-ovhcloud\n  drop_params: true\n")
        .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime = RegionalRuntime::new(
        &config,
        &client,
        Arc::new(ModelCatalog::default()),
        Arc::new(config.sections.user_url_policy.clone()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .unwrap();
    assert_eq!(
        runtime
            .compatible_m_z
            .maritalk_key
            .as_ref()
            .unwrap()
            .expose_secret(),
        "fixture-maritalk"
    );
    assert_eq!(
        runtime
            .compatible_m_z
            .ovhcloud_key
            .as_ref()
            .unwrap()
            .expose_secret(),
        "fixture-ovhcloud"
    );
    assert!(runtime.compatible_m_z.drop_params);
}
