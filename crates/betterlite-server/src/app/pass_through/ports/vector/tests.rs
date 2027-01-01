#![cfg(test)]

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_context::resource_config_selection::vector_stores::{
    VectorStoreFilesConfigTag, VectorStoresConfigTag,
};
use betterlite_core::api::managed_store_access::error::{
    ACCESS_DENIED_DETAIL, UNABLE_TO_VALIDATE_DETAIL,
};
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_openai::api::vector_store_records::records::pydantic::{
    IndexCreateLiteLlmParams, LiteLlmManagedVectorStoreIndex,
};
use betterlite_openai::api::vector_store_records::records::vector::{
    LiteLlmManagedVectorStore, VectorStoreIndexEndpoints,
};
use betterlite_openai::milvus_vector_store;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::milvus_vector_config::MilvusProviderPorts;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_passthrough::passthrough_azure_milvus::{
    AccessError, ProviderError, VectorAccessPort as _, VectorProvider, VectorProviderPort as _,
    VectorRegistryPort as _, VectorStoreIndex, VectorStoreParams,
};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::access::VectorAccessAdapter;
use super::{VectorProviderAdapter, VectorRegistryAdapter};
use crate::api::vector_search_routes::registry::{RegistryError, Stores};
use crate::routes::tests::{empty_config, state_for};
use crate::vertex_passthrough_routes::deps::{StoreAccessError, VertexStoreAccess as _};

const MILVUS_MISSING_KEY: &str = "MILVUS_API_KEY is not set. Either set it in the litellm_params or set the MILVUS_API_KEY environment variable.";
const MILVUS_MISSING_BASE: &str = "Milvus API base URL is required. Set MILVUS_API_BASE environment variable or pass api_base in litellm_params.";
const AZURE_MISSING_SERVICE: &str = "Azure AI Search service name is required. Provide it via litellm_params['azure_search_service_name'] or api_base parameter";
const INDEX_DENIED: &str = "User does not have permission to call vector store endpoint docs-index. Ask your administrator to add the necessary permissions to your API key/Team.";
const READ_GRANT: &str = r#"{"metadata":{"allowed_vector_store_indexes":[{"index_name":"docs-index","index_permissions":["read"]}]}}"#;

// the Milvus config's own table for every tag, as the route only asks for Milvus
struct MilvusTables;

impl VectorEndpointTables for MilvusTables {
    fn store_endpoints(&self, _config: VectorStoresConfigTag) -> VectorStoreIndexEndpoints {
        milvus_vector_store::endpoints()
    }

    fn file_endpoints(&self, _config: VectorStoreFilesConfigTag) -> VectorStoreIndexEndpoints {
        VectorStoreIndexEndpoints::default()
    }
}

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

fn key(fields: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

fn managed(fields: &str) -> LiteLlmManagedVectorStore {
    serde_json::from_str(fields).unwrap()
}

// one teamless store named docs, one store of team-a, and the docs-index pointing at docs
fn loaded() -> Arc<VectorStores> {
    let vector_stores = Arc::new(VectorStores::default());
    let mut stores = VectorStoreRegistry::default();
    stores.add_store(managed(
        r#"{"vector_store_id":"vs-1","vector_store_name":"docs"}"#,
    ));
    stores.add_store(managed(
        r#"{"vector_store_id":"vs-team","vector_store_name":"private","team_id":"team-a"}"#,
    ));
    *vector_stores.stores.write().unwrap() = Some(stores);
    *vector_stores.indexes.write().unwrap() = Some(VectorStoreIndexRegistry {
        indexes: vec![LiteLlmManagedVectorStoreIndex {
            id: "index-1".to_owned(),
            index_name: "docs-index".to_owned(),
            litellm_params: IndexCreateLiteLlmParams {
                vector_store_index: "collection-a".to_owned(),
                vector_store_name: "docs".to_owned(),
            },
            index_info: None,
            created_at: None,
            created_by: None,
            updated_at: None,
            updated_by: None,
        }],
    });
    vector_stores
}

fn access(vector_stores: Arc<VectorStores>) -> VectorAccessAdapter {
    VectorAccessAdapter {
        vector_stores,
        stores: Stores::new(&state_for(&empty_config()), None),
        tables: Arc::new(MilvusTables),
    }
}

fn milvus_request(path: &str) -> Request {
    Request::builder()
        .method("POST")
        .uri(path)
        .body(Body::empty())
        .unwrap()
}

#[test]
fn registry_answers_no_registry_until_a_loader_creates_one() {
    let registry = VectorRegistryAdapter {
        vector_stores: Arc::new(VectorStores::default()),
    };

    assert!(!registry.has_index_registry());
    assert!(!registry.has_store_registry());
    assert!(!registry.is_index("docs-index"));
    assert!(registry.index_by_name("docs-index").is_none());
    assert!(registry.store_by_name("docs").is_none());
}

#[test]
fn registry_counts_an_empty_registry_as_present() {
    let vector_stores = Arc::new(VectorStores::default());
    *vector_stores.stores.write().unwrap() = Some(VectorStoreRegistry::default());
    *vector_stores.indexes.write().unwrap() = Some(VectorStoreIndexRegistry::default());
    let registry = VectorRegistryAdapter { vector_stores };

    assert!(registry.has_index_registry());
    assert!(registry.has_store_registry());
    assert!(!registry.is_index("docs-index"));
}

#[test]
fn registry_reads_the_loaded_index_and_store_by_name() {
    let registry = VectorRegistryAdapter {
        vector_stores: loaded(),
    };

    assert!(registry.is_index("docs-index"));
    assert!(!registry.is_index("docs"));
    assert_eq!(
        registry.index_by_name("docs-index"),
        Some(VectorStoreIndex {
            vector_store_name: "docs".to_owned(),
            vector_store_index: "collection-a".to_owned(),
        })
    );
    let store = registry.store_by_name("docs").unwrap();
    assert_eq!(store.0.vector_store_id.as_deref(), Some("vs-1"));
    assert!(registry.store_by_name("vs-1").is_none());
}

#[rstest]
#[case::teamless_store(r#"{"user_role":"internal_user"}"#, "vs-1", Ok(()))]
#[case::proxy_admin(r#"{"user_role":"proxy_admin"}"#, "vs-team", Ok(()))]
#[case::team_store_without_a_grant(
    r#"{"user_role":"internal_user"}"#,
    "vs-team",
    Err(ACCESS_DENIED_DETAIL)
)]
#[tokio::test]
async fn store_access_runs_the_managed_store_policy(
    #[case] caller: &str,
    #[case] vector_store_id: &str,
    #[case] expected: Result<(), &str>,
) {
    let adapter = access(loaded());
    let store = adapter
        .managed_store(vector_store_id)
        .await
        .unwrap()
        .unwrap();

    let answer = adapter.assert_store_access(&store, &key(caller)).await;

    assert_eq!(
        answer,
        expected.map_err(|detail| AccessError {
            status: 403,
            detail: detail.to_owned(),
        })
    );
}

#[tokio::test]
async fn vertex_store_access_reads_the_shared_registry() {
    let adapter = access(loaded());

    let found = adapter.managed_store("vs-1").await.unwrap().unwrap();

    assert_eq!(found.0.vector_store_name.as_deref(), Some("docs"));
    assert!(adapter.managed_store("vs-unknown").await.unwrap().is_none());
    assert_eq!(
        adapter
            .assert_access(&found, &key(r#"{"user_role":"internal_user"}"#))
            .await,
        Ok(())
    );
}

#[tokio::test]
async fn checks_fail_closed_when_the_grant_lookups_did_not_build() {
    let adapter = VectorAccessAdapter {
        vector_stores: loaded(),
        stores: Err(RegistryError::Access),
        tables: Arc::new(MilvusTables),
    };
    let store = ManagedVectorStore(managed(r#"{"vector_store_id":"vs-1"}"#));
    let caller = key(r#"{"user_role":"internal_user"}"#);

    assert_eq!(
        adapter.assert_store_access(&store, &caller).await,
        Err(AccessError {
            status: 500,
            detail: UNABLE_TO_VALIDATE_DETAIL.to_owned(),
        })
    );
    assert_eq!(
        adapter.managed_store("vs-1").await,
        Err(StoreAccessError {
            status: 500,
            detail: UNABLE_TO_VALIDATE_DETAIL.to_owned(),
        })
    );
}

#[rstest]
#[case::proxy_admin(r#"{"user_role":"proxy_admin"}"#, Ok(()))]
#[case::internal_user(
    r#"{"user_role":"internal_user"}"#,
    Err("Only proxy admins can create vector store indexes. Contact your LiteLLM administrator.")
)]
#[tokio::test]
async fn index_create_needs_a_proxy_admin(
    #[case] caller: &str,
    #[case] expected: Result<(), &str>,
) {
    let answer = access(loaded()).assert_admin_for_index_create(&key(caller));

    assert_eq!(
        answer,
        expected.map_err(|detail| AccessError {
            status: 403,
            detail: detail.to_owned(),
        })
    );
}

#[rstest]
#[case::admin_writes(
    r#"{"user_role":"proxy_admin"}"#,
    "/milvus/v2/vectordb/entities/upsert",
    true
)]
#[case::read_grant_searches(READ_GRANT, "/milvus/v2/vectordb/entities/search", true)]
#[case::read_grant_cannot_write(READ_GRANT, "/milvus/v2/vectordb/entities/upsert", false)]
#[case::no_grant(
    r#"{"user_role":"internal_user"}"#,
    "/milvus/v2/vectordb/entities/search",
    false
)]
#[case::unlisted_endpoint(READ_GRANT, "/milvus/v2/vectordb/collections/list", false)]
#[tokio::test]
async fn index_endpoint_check_follows_the_provider_table(
    #[case] caller: &str,
    #[case] path: &str,
    #[case] allowed: bool,
) {
    let answer = access(loaded()).check_index_endpoint(
        VectorProvider::Milvus,
        "docs-index",
        &milvus_request(path),
        &key(caller),
    );

    let expected = if allowed {
        Ok(())
    } else {
        Err(AccessError {
            status: 403,
            detail: INDEX_DENIED.to_owned(),
        })
    };
    assert_eq!(answer, expected);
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
#[case::azure_api_base_wins(
    VectorProvider::AzureAi,
    &[],
    Some("https://search.test/"),
    Some("service"),
    Ok("https://search.test")
)]
#[case::azure_service_name(
    VectorProvider::AzureAi,
    &[],
    None,
    Some("service"),
    Ok("https://service.search.windows.net")
)]
#[case::azure_neither(VectorProvider::AzureAi, &[], None, None, Err(AZURE_MISSING_SERVICE))]
#[case::milvus_store_base(
    VectorProvider::Milvus,
    &[],
    Some("https://store.milvus.test/"),
    None,
    Ok("https://store.milvus.test")
)]
#[case::milvus_environment_base(
    VectorProvider::Milvus,
    &[("MILVUS_API_BASE", "https://env.milvus.test/")],
    None,
    None,
    Ok("https://env.milvus.test")
)]
#[case::milvus_no_base(VectorProvider::Milvus, &[], None, None, Err(MILVUS_MISSING_BASE))]
#[tokio::test]
async fn milvus_and_azure_urls_come_from_their_provider_configs(
    #[case] provider_name: VectorProvider,
    #[case] environment: &[(&str, &str)],
    #[case] api_base: Option<&str>,
    #[case] service_name: Option<&str>,
    #[case] expected: Result<&str, &str>,
) {
    let url = provider(environment)
        .complete_url(
            provider_name,
            &params(Some("search-key"), api_base, service_name),
        )
        .await;

    assert_eq!(
        url,
        expected
            .map(str::to_owned)
            .map_err(|message| ProviderError {
                message: message.to_owned(),
            })
    );
}
