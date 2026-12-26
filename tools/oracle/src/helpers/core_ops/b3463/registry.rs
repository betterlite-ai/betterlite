use std::convert::Infallible;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_resource_grants::managed_rows::{
    ManagedRowsQuery, ManagedVectorStoreCache, ManagedVectorStoreRows, VectorStoreRow,
    VectorStoreRowsFailure,
};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::TeamRequest;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_core::api::managed_store_access::lookup::ManagedStoreRegistry;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::managed_resource_rows::files::ManagedVectorStoresTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;

pub(super) struct Registry<'case> {
    pub(super) stores: &'case [LiteLlmManagedVectorStore],
    pub(super) checked: Mutex<Vec<String>>,
}

impl ManagedStoreRegistry for Registry<'_> {
    type Error = Infallible;

    fn lookup(
        &self,
        vector_store_id: &str,
    ) -> Result<Option<LiteLlmManagedVectorStore>, Infallible> {
        self.checked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(vector_store_id.to_owned());
        Ok(self
            .stores
            .iter()
            .find(|row| row.vector_store_id.as_deref() == Some(vector_store_id))
            .cloned())
    }
}

pub(super) struct Offline;

#[async_trait]
impl ManagedVectorStoreRows for Offline {
    async fn by_uuids(
        &self,
        _query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl ManagedVectorStoreCache for Offline {
    fn management_ttl(&self) -> f64 {
        0.0
    }

    async fn read(&self, _key: &str) -> Result<Option<ManagedVectorStoresTable>, PayloadError> {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _row: &ManagedVectorStoresTable,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }
}

#[async_trait]
impl UiSessionTeams for Offline {
    fn has_database(&self) -> bool {
        false
    }

    async fn user_teams(
        &self,
        _user_id: &str,
        _fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        Ok(None)
    }
}

#[async_trait]
impl TeamLoader for Offline {
    async fn load_team(
        &self,
        _request: TeamRequest<'_>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        Err(TeamLookupError::NoDatabase)
    }
}

#[async_trait]
impl ObjectPermissionLookup for Offline {
    fn has_database(&self) -> bool {
        false
    }

    async fn load_permission(
        &self,
        _object_permission_id: &str,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
        Ok(None)
    }
}
