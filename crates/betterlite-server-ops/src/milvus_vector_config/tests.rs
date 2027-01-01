#![cfg(test)]

use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_passthrough::passthrough_azure_milvus::VectorStoreParams;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::{MilvusProviderPorts, auth_headers};

const MISSING_KEY: &str = "MILVUS_API_KEY is not set. Either set it in the litellm_params or set the MILVUS_API_KEY environment variable.";
const MISSING_BASE: &str = "Milvus API base URL is required. Set MILVUS_API_BASE environment variable or pass api_base in litellm_params.";

fn milvus_ports(environment: &[(&str, &str)]) -> MilvusProviderPorts {
    MilvusProviderPorts {
        secrets: Arc::new(SecretLookup::environment_only()),
        environment: environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

fn store_params(api_key: Option<&str>, api_base: Option<&str>) -> VectorStoreParams {
    VectorStoreParams {
        api_key: api_key.map(SecretString::from),
        api_base: api_base.map(str::to_owned),
        azure_search_service_name: None,
    }
}

#[test]
fn port_auth_headers_send_the_store_key_as_a_bearer_token() {
    let headers = auth_headers(&store_params(Some("sk-milvus"), None)).unwrap();

    assert_eq!(
        headers,
        IndexMap::from([("Authorization".to_owned(), "Bearer sk-milvus".to_owned())])
    );
}

#[rstest]
#[case::missing(None)]
#[case::empty(Some(""))]
fn port_auth_headers_refuse_a_store_without_a_key(#[case] api_key: Option<&str>) {
    let error = auth_headers(&store_params(api_key, Some("https://milvus.example"))).unwrap_err();

    assert_eq!(error.to_string(), MISSING_KEY);
}

#[rstest]
#[case::params_base_wins(
    Some("https://store.milvus.example/"),
    "https://env.milvus.example",
    "https://store.milvus.example"
)]
#[case::env_base_without_params_base(
    None,
    "https://env.milvus.example//",
    "https://env.milvus.example"
)]
#[case::env_base_for_an_empty_params_base(
    Some(""),
    "https://env.milvus.example/",
    "https://env.milvus.example"
)]
#[case::params_base_keeps_its_path(
    Some("https://store.milvus.example/proxy/"),
    "",
    "https://store.milvus.example/proxy"
)]
#[tokio::test]
async fn url_reads_milvus_api_base_through_the_reader(
    #[case] api_base: Option<&str>,
    #[case] environment_base: &str,
    #[case] expected: &str,
) {
    let ports = milvus_ports(&[("MILVUS_API_BASE", environment_base)]);

    let url = ports
        .complete_url(&store_params(None, api_base))
        .await
        .unwrap();

    assert_eq!(url, expected);
}

#[rstest]
#[case::nothing_set(None, &[])]
#[case::both_empty(Some(""), &[("MILVUS_API_BASE", "")])]
#[case::only_a_key_in_the_environment(None, &[("MILVUS_API_KEY", "sk-milvus")])]
// get_secret_str answers None for a text the reader reads as a bool, so a direct environment read would differ here
#[case::boolean_text_in_the_environment(None, &[("MILVUS_API_BASE", "true")])]
#[tokio::test]
async fn url_refuses_a_store_without_a_base(
    #[case] api_base: Option<&str>,
    #[case] environment: &[(&str, &str)],
) {
    let ports = milvus_ports(environment);

    let error = ports
        .complete_url(&store_params(Some("sk-milvus"), api_base))
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), MISSING_BASE);
}
