use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::auth_resource_grants::managed_rows::{
    ManagedVectorStoreCache, ManagedVectorStoreRows,
};
use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::managed_store_access::assertion::assert_can_access_store_id;
use betterlite_core::api::managed_store_access::error::ManagedStoreAccessError;
use betterlite_core::api::managed_store_access::lookup::ManagedStoreLookup;
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables;
use betterlite_core::api::vector_store_access::VectorStoreAccess;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;

use super::processing::{ProcessorSettings, VectorFileProcessing};
use crate::api::vector_file_resolution::RoutingDeps;

// Everything the three reads resolve with: the router catalogue, B10014's store lookup, B1061's tables and B004's processor
pub struct VectorFileRoutesState<Catalog, Grants> {
    pub catalog: Option<Arc<Catalog>>,
    pub grants: Arc<Grants>,
    pub managed_files: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub require_managed_files: bool,
    pub registry: Option<Arc<VectorStoreRegistry>>,
    pub database: bool,
    pub cache: Arc<dyn ManagedVectorStoreCache>,
    pub rows: Arc<dyn ManagedVectorStoreRows>,
    pub permissions: Arc<dyn ObjectPermissionLookup>,
    pub teams: Arc<dyn TeamLoader>,
    pub session_teams: Arc<dyn UiSessionTeams>,
    pub tables: Arc<dyn VectorEndpointTables>,
    pub processing: Arc<dyn VectorFileProcessing>,
    pub settings: ProcessorSettings,
}

impl<Catalog, Grants> VectorFileRoutesState<Catalog, Grants> {
    // assert_user_can_access_vector_store_id over the path store id, before the file resolution runs
    pub(crate) async fn store_access(
        &self,
        vector_store_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<ManagedVectorStore>, ManagedStoreAccessError<Infallible>>
    where
        Catalog: Send + Sync,
        Grants: Send + Sync,
    {
        let lookup = ManagedStoreLookup {
            registry: self.registry.as_deref(),
            database: self.database,
            cache: self.cache.as_ref(),
            rows: self.rows.as_ref(),
        };
        let access = VectorStoreAccess {
            permissions: self.permissions.as_ref(),
            teams: self.teams.as_ref(),
            session_teams: self.session_teams.as_ref(),
        };
        assert_can_access_store_id(&lookup, &access, vector_store_id, auth, None).await
    }

    // The router, grant and managed-file ports B1075 reads
    pub(crate) fn routing_deps(&self) -> RoutingDeps<'_, Catalog, Grants> {
        RoutingDeps {
            catalog: self.catalog.as_deref(),
            grants: self.grants.as_ref(),
            managed_files: self.managed_files.as_deref(),
            require_managed_files: self.require_managed_files,
        }
    }
}
