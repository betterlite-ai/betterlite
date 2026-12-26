use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::header::ACCEPT;
use rstest::rstest;

use super::{catalog, chat_operation, deployment, object};
use crate::legacy_dispatch::proxy;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

fn experimental_handler(mut entry: Deployment) -> Deployment {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let lookup = BTreeMap::new();
    let config = ConfigLoader { lookup }.load("model_list: []\n").unwrap();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::default(),
    };
    let mut runtime = RegionalRuntime::new(
        &config,
        &client,
        Arc::new(ModelCatalog::default()),
        Arc::new(config.sections.user_url_policy.clone()),
        secrets,
    )
    .unwrap();
    runtime.hosted.experimental_handler = true;
    entry.regional = Some(Arc::new(runtime));
    entry
}
const STREAMED: &str = r#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const DECLINED: &str = r#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#;
const PLAIN: &str =
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const ASKED: &str = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
const KEPT: &str = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#;
#[rstest]
#[case::custom_base("https://proxy.example", STREAMED, false, PLAIN)]
#[case::openai_base("https://api.openai.com/v1", STREAMED, false, ASKED)]
#[case::callers_options("https://api.openai.com/v1", DECLINED, false, KEPT)]
#[case::experimental_handler("https://api.openai.com/v1", STREAMED, true, PLAIN)]
fn the_proxy_stream_options_follow_the_base(
    #[case] api_base: &str,
    #[case] given: &str,
    #[case] experimental: bool,
    #[case] expected: &str,
) {
    let mut entry = deployment("gpt-4o", api_base, Some("test-key"));
    if experimental {
        entry = experimental_handler(entry);
    }
    let call = proxy::prepare(&chat_operation(given.as_bytes(), true), &entry, &catalog()).unwrap();
    assert_eq!(object(&call.body), object(expected.as_bytes()));
    assert_eq!(call.headers.contains_key(ACCEPT), !experimental);
}
