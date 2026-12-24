#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::milvus_vector_config::MilvusProviderPorts;
use betterlite_server_passthrough::passthrough_azure_milvus::{
    AccessError, ProviderError, VectorAccessPort as _, VectorProvider, VectorProviderPort as _,
    VectorRegistryPort as _, VectorStoreParams,
};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::{VectorAccessAdapter, VectorProviderAdapter, VectorRegistryAdapter};
use crate::vertex_passthrough_routes::deps::{StoreAccessError, VertexStoreAccess as _};

const NO_REGISTRY: &str = "no vector store registry is installed";
const MILVUS_MISSING_KEY: &str = "MILVUS_API_KEY is not set. Either set it in the litellm_params or set the MILVUS_API_KEY environment variable.";
const MILVUS_MISSING_BASE: &str = "Milvus API base URL is required. Set MILVUS_API_BASE environment variable or pass api_base in litellm_params.";

fn provider(environment: &[(&str, &str)]) -> VectorProviderAdapter {
    VectorProviderAdapter {
        milvus: MilvusProviderPorts {
            secrets: Arc::new(SecretLookup::environment_only()),
            environment: environment
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        },
    }
}

fn params(
    api_key: Option<&str>,
    api_base: Option<&str>,
    service_name: Option<&str>,
) -> VectorStoreParams {
    VectorStoreParams {
        api_key: api_key.map(SecretString::from),
        api_base: api_base.map(str::to_owned),
        azure_search_service_name: service_name.map(str::to_owned),
    }
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn refusal() -> AccessError {
    AccessError {
        status: 500,
        detail: NO_REGISTRY.to_owned(),
    }
}

#[test]
fn registry_answers_as_if_no_registry_was_loaded() {
    let registry = VectorRegistryAdapter;

    assert!(!registry.has_index_registry());
    assert!(!registry.has_store_registry());
    assert!(!registry.is_index("docs-index"));
    assert!(registry.index_by_name("docs-index").is_none());
    assert!(registry.store_by_name("docs").is_none());
}

#[tokio::test]
async fn access_checks_fail_closed_without_a_registry() {
    let access = VectorAccessAdapter;
    let key = caller();
    let store = ManagedVectorStore(LiteLlmManagedVectorStore::default());
    let request = Request::new(Body::empty());

    assert_eq!(
        access.assert_store_access(&store, &key).await,
        Err(refusal())
    );
    assert_eq!(
        access.check_index_endpoint(VectorProvider::AzureAi, "docs-index", &request, &key),
        Err(refusal())
    );
    assert_eq!(access.assert_admin_for_index_create(&key), Err(refusal()));
}

#[tokio::test]
async fn vertex_store_access_finds_no_store_and_refuses_access() {
    let access = VectorAccessAdapter;
    let store = ManagedVectorStore(LiteLlmManagedVectorStore::default());

    assert!(access.managed_store("vs-1").await.unwrap().is_none());
    assert_eq!(
        access.assert_access(&store, &caller()).await,
        Err(StoreAccessError {
            status: 500,
            detail: NO_REGISTRY.to_owned(),
        })
    );
}

#[test]
fn azure_reaches_the_search_config_for_headers() {
    let headers = provider(&[])
        .auth_headers(
            VectorProvider::AzureAi,
            &params(Some("search-key"), None, None),
        )
        .unwrap();

    assert_eq!(
        headers,
        IndexMap::from([("api-key".to_owned(), "search-key".to_owned())])
    );
}

#[test]
fn azure_without_a_key_answers_the_config_error() {
    let error = provider(&[])
        .auth_headers(VectorProvider::AzureAi, &params(None, None, Some("search")))
        .unwrap_err();

    assert_eq!(
        error,
        ProviderError {
            message: "api_key is required".to_owned(),
        }
    );
}

#[rstest]
#[case::api_base_wins(
    Some("https://search.test/"),
    Some("service"),
    Ok("https://search.test")
)]
#[case::service_name(None, Some("service"), Ok("https://service.search.windows.net"))]
#[case::neither(
    None,
    None,
    Err(
        "Azure AI Search service name is required. Provide it via litellm_params['azure_search_service_name'] or api_base parameter"
    )
)]
fn azure_reaches_the_search_config_for_the_url(
    #[case] api_base: Option<&str>,
    #[case] service_name: Option<&str>,
    #[case] expected: Result<&str, &str>,
) {
    let url = provider(&[]).complete_url(
        VectorProvider::AzureAi,
        &params(Some("search-key"), api_base, service_name),
    );

    assert_eq!(
        url,
        expected
            .map(str::to_owned)
            .map_err(|message| ProviderError {
                message: message.to_owned(),
            })
    );
}

#[rstest]
#[case::relative(
    "v2/vectordb/entities/search",
    "https://milvus.test/proxy/v2/vectordb/entities/search"
)]
#[case::absolute(
    "/v2/vectordb/entities/search",
    "https://milvus.test/proxy/v2/vectordb/entities/search"
)]
#[case::trailing_slash("v2/collections/", "https://milvus.test/proxy/v2/collections/")]
fn target_url_keeps_the_base_path(#[case] endpoint: &str, #[case] expected: &str) {
    let target = provider(&[])
        .target_url("https://milvus.test/proxy", endpoint)
        .unwrap();

    assert_eq!(target, expected);
}

#[test]
fn target_url_refuses_a_base_that_is_not_a_url() {
    let error = provider(&[])
        .target_url("not a url", "v2/collections")
        .unwrap_err();

    assert_eq!(error.message, "relative URL without a base");
}

#[rstest]
#[case::milvus(VectorProvider::Milvus)]
#[case::azure(VectorProvider::AzureAi)]
fn milvus_and_azure_both_have_a_provider_config(#[case] provider_name: VectorProvider) {
    assert!(provider(&[]).has_config(provider_name));
}

#[test]
fn milvus_headers_come_from_the_milvus_ports() {
    let headers = provider(&[])
        .auth_headers(
            VectorProvider::Milvus,
            &params(Some("sk-milvus"), None, None),
        )
        .unwrap();

    assert_eq!(
        headers,
        IndexMap::from([("Authorization".to_owned(), "Bearer sk-milvus".to_owned())])
    );
}

#[test]
fn milvus_header_error_passes_through_unchanged() {
    let error = provider(&[])
        .auth_headers(VectorProvider::Milvus, &params(None, None, None))
        .unwrap_err();

    assert_eq!(error.message, MILVUS_MISSING_KEY);
}

#[rstest]
#[case::store_base(&[], Some("https://store.milvus.test/"), Ok("https://store.milvus.test"))]
#[case::environment_base(
    &[("MILVUS_API_BASE", "https://env.milvus.test/")],
    None,
    Ok("https://env.milvus.test")
)]
#[case::no_base(&[], None, Err(MILVUS_MISSING_BASE))]
fn milvus_url_comes_from_the_milvus_ports(
    #[case] environment: &[(&str, &str)],
    #[case] api_base: Option<&str>,
    #[case] expected: Result<&str, &str>,
) {
    let url = provider(environment).complete_url(
        VectorProvider::Milvus,
        &params(Some("sk-milvus"), api_base, None),
    );

    assert_eq!(
        url,
        expected
            .map(str::to_owned)
            .map_err(|message| ProviderError {
                message: message.to_owned(),
            })
    );
}
