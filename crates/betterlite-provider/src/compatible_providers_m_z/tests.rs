#![cfg(test)]

use crate::compatible_providers::Compatible;
use crate::provider::Adapter as _;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::sync::Arc;

#[rstest]
#[case::maritalk("maritalk")]
#[case::nadir("nadir")]
#[case::ovhcloud("ovhcloud")]
#[case::moonshot("moonshot")]
#[case::morph("morph")]
#[case::nebius("nebius")]
#[case::novita("novita")]
#[case::nscale("nscale")]
#[case::v0("v0")]
#[case::wandb("wandb")]
#[case::zai("zai")]
#[case::meta_llama("meta_llama")]
#[case::sambanova("sambanova")]
#[case::sail("sail")]
fn registers_compatible_hosts(#[case] slug: &str) {
    let adapter = Compatible::from_slug(slug).unwrap();
    assert_eq!(adapter.provider.to_string(), slug);
}

#[tokio::test]
async fn runtime_carries_loaded_settings() {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("litellm_settings:\n  maritalk_key: fixture-maritalk\n  ovhcloud_key: fixture-ovhcloud\n  drop_params: true\n")
        .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime =
        RegionalRuntime::new(&config, &client, Arc::new(ModelCatalog::default())).unwrap();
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
