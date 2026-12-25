#![cfg(test)]
use super::capabilities;
use crate::live_catalog::tests::store_over;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;

#[rstest]
#[case::supported(true)]
#[case::unsupported(false)]
#[tokio::test]
async fn host_capabilities_follow_the_catalog(#[case] supported: bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .unwrap();
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    let source = format!(
        r#"{{"deepseek/fixture":{{"litellm_provider":"deepseek","mode":"chat","supports_function_calling":{supported},"supports_reasoning":{supported},"supports_vision":{supported}}}}}"#
    );
    let catalog = ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap();
    let runtime = RegionalRuntime::new(
        &config,
        &client,
        store_over(Arc::new(catalog)),
        Arc::new(config.sections.user_url_policy.clone()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .unwrap();
    let mut selected =
        Deployment::from_params(serde_json::from_str(r#"{"model":"fixture"}"#).unwrap()).unwrap();
    selected.regional = Some(Arc::new(runtime));
    let (chat, vision) = capabilities(ProviderId::Deepseek, &selected);
    assert_eq!(chat.supports_function_calling, supported);
    assert_eq!(chat.supports_reasoning, supported);
    assert_eq!(vision, supported);
}
