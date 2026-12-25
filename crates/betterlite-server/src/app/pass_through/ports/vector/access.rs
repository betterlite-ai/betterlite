use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::canonical::{
    RequestRouteSource, ScopeFields, decoded_route_path,
};
use betterlite_auth::vector_index_admin::{IndexOperation, require_index_admin};
use betterlite_core::api::managed_store_access::assertion::assert_can_access_vector_store;
use betterlite_core::api::managed_store_access::error::UNABLE_TO_VALIDATE_DETAIL;
use betterlite_core::api::managed_store_access::lookup::{
    ManagedStoreLookup, get_managed_vector_store,
};
use betterlite_core::api::vector_endpoint_access::{
    EndpointDecision, VectorEndpointAccess, VectorEndpointTables, store_endpoint_decision,
};
use betterlite_core::api::vector_store_access::VectorStoreAccess;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_passthrough::passthrough_azure_milvus::{
    AccessError, VectorAccessPort, VectorProvider,
};

use crate::api::vector_search_routes::registry::{RegistryError, Stores};
use crate::vertex_passthrough_routes::deps::{StoreAccessError, VertexStoreAccess};

// the status assert_proxy_admin_for_vector_store_index_management raises
const FORBIDDEN: u16 = 403;
// the status a store check fails closed with when no grant lookup could be built
const UNVALIDATED: u16 = 500;

// B10014's store checks over the vector routes' grant lookups, B1061's index check over the provider tables, B9998's store registry
pub struct VectorAccessAdapter {
    pub(crate) vector_stores: Arc<VectorStores>,
    pub(crate) stores: Result<Stores, RegistryError>,
    pub(crate) tables: Arc<dyn VectorEndpointTables>,
}

impl VectorAccessAdapter {
    // the grant lookups, or the fail-closed 500 a check answers when they did not build
    fn grant_stores(&self) -> Result<&Stores, AccessError> {
        self.stores.as_ref().map_err(|error| {
            tracing::warn!(%error, "the vector store grant lookups did not build");
            AccessError {
                status: UNVALIDATED,
                detail: UNABLE_TO_VALIDATE_DETAIL.to_owned(),
            }
        })
    }
}

#[async_trait]
impl VectorAccessPort for VectorAccessAdapter {
    // assert_user_can_access_vector_store: a 403 with LiteLLM's detail unless B1060's policy allows the store
    async fn assert_store_access(
        &self,
        store: &ManagedVectorStore,
        key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError> {
        let stores = self.grant_stores()?;
        let access = VectorStoreAccess {
            permissions: stores,
            teams: stores.teams.as_ref(),
            session_teams: stores.users.as_ref(),
        };
        assert_can_access_vector_store(&access, store, key, None)
            .await
            .map_err(|error| AccessError {
                status: error.status(),
                detail: error.detail(),
            })
    }

    // is_allowed_to_call_vector_store_endpoint: the route keeps going on True and on None alike
    fn check_index_endpoint(
        &self,
        provider: VectorProvider,
        index_name: &str,
        request: &Request,
        key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError> {
        let raw_path = request.uri().path();
        let decoded = decoded_route_path(raw_path);
        let path = decoded.as_deref().unwrap_or(raw_path);
        let access = VectorEndpointAccess {
            provider: match provider {
                VectorProvider::Milvus => ProviderId::Milvus,
                VectorProvider::AzureAi => ProviderId::AzureAi,
            },
            vector_store_id: index_name,
            method: request.method().as_str(),
            route: RequestRouteSource {
                scope: Some(ScopeFields {
                    path: Some(path),
                    app_root_path: None,
                    root_path: None,
                }),
                url_path: path,
            },
            auth: key,
            tables: self.tables.as_ref(),
        };
        match store_endpoint_decision(&access) {
            Ok(EndpointDecision::Allowed | EndpointDecision::NotApplicable) => Ok(()),
            Err(error) => Err(AccessError {
                status: error.status(),
                detail: error.to_string(),
            }),
        }
    }

    // assert_proxy_admin_for_vector_store_index_management with operation create
    fn assert_admin_for_index_create(&self, key: &UserAPIKeyAuth) -> Result<(), AccessError> {
        require_index_admin(key, IndexOperation::Create).map_err(|error| AccessError {
            status: FORBIDDEN,
            detail: error.to_string(),
        })
    }
}

#[async_trait]
impl VertexStoreAccess for VectorAccessAdapter {
    // get_litellm_managed_vector_store: B9998's store registry first, then the shared cache and the database
    async fn managed_store(
        &self,
        vector_store_id: &str,
    ) -> Result<Option<ManagedVectorStore>, StoreAccessError> {
        let stores = self.grant_stores().map_err(StoreAccessError::from)?;
        let lookup = ManagedStoreLookup {
            registry: Some(self.vector_stores.as_ref()),
            database: stores.database.is_some(),
            cache: stores.cache.as_ref(),
            rows: stores,
        };
        get_managed_vector_store(&lookup, vector_store_id)
            .await
            .map_err(|error| StoreAccessError {
                status: error.status(),
                detail: error.detail(),
            })
    }

    // assert_user_can_access_vector_store, the one check the vector store routes run too
    async fn assert_access(
        &self,
        store: &ManagedVectorStore,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), StoreAccessError> {
        self.assert_store_access(store, auth)
            .await
            .map_err(StoreAccessError::from)
    }
}

impl From<AccessError> for StoreAccessError {
    fn from(error: AccessError) -> Self {
        Self {
            status: error.status,
            detail: error.detail,
        }
    }
}
