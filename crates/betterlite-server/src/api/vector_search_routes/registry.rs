use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionSource, PermissionError, PermissionStores, get_object_permission,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_read::adapter::AuthReadAdapter;
use betterlite_auth::auth_read::table::{AuthReadError, ReadContext};
use betterlite_auth::auth_resource_grants::managed_rows::{
    ManagedRowsQuery, ManagedVectorStoreRows, VectorStoreRow, VectorStoreRowsFailure,
};
use betterlite_auth::auth_resource_grants::postgres::open_grant_rows;
use betterlite_auth::auth_resource_grants::rows::ManagedVectorStoreTable;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::credentials::CredentialItem;
use betterlite_core::api::managed_store_access::assertion::assert_can_access_vector_store;
use betterlite_core::api::managed_store_access::lookup::{
    ManagedStoreLookup, get_managed_vector_store,
};
use betterlite_core::api::vector_store_access::VectorStoreAccess;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_core::api::vector_store_registry::error::VectorStoreRegistryError;
use betterlite_core::api::vector_store_registry::store::{
    VectorStoreCredentials, VectorStoreRegistry,
};
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::credentials::{Credential, CredentialLookup};
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tokio::time::timeout;
use uuid::Uuid;

use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_management_read::database::PostgresVectorDatabase;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::central_auth_checks::build::stores::permission_store;
use crate::state::central_auth_checks::build::{GatewayCache, tracker};
use crate::state::end_user_identity::{production_cache, user_lookup};

#[derive(Debug, Error)]
pub(crate) enum RegistryError {
    #[error(transparent)]
    Configuration(#[from] VectorStoreRegistryError),
    #[error("could not initialize vector store access checks")]
    Access,
}

// The configured credential_list, secret in memory and text-only: a credential value the SDK loader cannot send is left out
pub(crate) struct ConfigCredentials(Vec<Credential>);

impl ConfigCredentials {
    #[rustfmt::skip]
    fn new(items: &[CredentialItem]) -> Self {
        let credentials = items.iter().map(|item| Credential {
            credential_name: item.credential_name.clone(),
            credential_values: item.credential_values.0.iter().filter_map(|(name, value)| match value.expose_json() {
                JsonData::String(text) => Some((name.clone(), SecretString::from(text))),
                JsonData::Null | JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => None,
            }).collect(),
        }).collect();
        Self(credentials)
    }
}

impl CredentialLookup for ConfigCredentials {
    fn find_credential(&self, credential_name: &str) -> Option<&Credential> {
        self.0
            .iter()
            .find(|credential| credential.credential_name == credential_name)
    }
}

impl VectorStoreCredentials for ConfigCredentials {
    #[rustfmt::skip]
    fn credential_values(&self, credential_name: &str) -> JsonObject {
        self.find_credential(credential_name).map_or_else(JsonObject::new, |credential| {
            credential.credential_values.iter().map(|(name, value)| (name.clone(), Json::Text(value.expose_secret().to_owned()))).collect()
        })
    }
}

pub(crate) struct Stores {
    pub(crate) registry: VectorStoreRegistry,
    pub(crate) database: Option<PostgresVectorDatabase>,
    pub(crate) credentials: Arc<ConfigCredentials>,
    pub(crate) next_id: fn() -> Uuid,
    pub(crate) deadline: Duration,
    teams: TeamLookup,
    pub(super) users: Arc<UserLookup>,
    cache: Arc<GatewayCache>,
    reads: ReadContext,
}

impl Stores {
    #[rustfmt::skip]
    pub(crate) fn new(state: &Arc<ServerState>, db: Option<Arc<PostgresStore>>) -> Result<Self, RegistryError> {
        let (registry, credentials) = load_registry(state)?;
        let tasks = &state.auth_key_lookup.tasks;
        let settings = &state.end_user_identity.validation.settings;
        let cache = Slot::composed(&state.auth_key_lookup)
            .map(|ports| Arc::clone(&ports.cache))
            .or_else(|| production_cache(&settings.cache))
            .ok_or(RegistryError::Access)?;
        let users = user_lookup(db.as_ref(), &cache, settings, tasks).ok_or(RegistryError::Access)?;
        let mut teams = empty_team_lookup();
        if let Some(store) = &db {
            teams = team_lookup(store, settings.deadline_seconds, tasks.clone());
            if let Some(database) = &mut teams.database {
                let reader: Arc<dyn ObjectPermissionStore> = Arc::new(permission_store(store, settings, tasks));
                database.permission_reader = Arc::clone(&reader);
                database.permission_writer = reader;
            }
            teams.permission_cache = Arc::<GatewayCache>::clone(&cache);
        }
        Ok(Self {
            registry,
            database: db.map(PostgresVectorDatabase::new),
            credentials: Arc::clone(&credentials),
            next_id: state.executor.next_id,
            deadline: Duration::try_from_secs_f64(state.config.sections.database_failures.deadline_seconds).unwrap_or(Duration::MAX),
            teams,
            users,
            cache,
            reads: ReadContext { default_deadline_seconds: settings.deadline_seconds, tracker: Arc::new(tracker()), tasks: tasks.clone() },
        })
    }

    pub(crate) async fn overlay(
        &self,
        data: &mut Object,
        id: &str,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<(), Box<Response>> {
        let lookup = ManagedStoreLookup {
            registry: Some(&self.registry),
            database: self.database.is_some(),
            cache: self.cache.as_ref(),
            rows: self,
        };
        let managed = timeout(self.deadline, get_managed_vector_store(&lookup, id))
            .await
            .map_err(|_elapsed| Box::new(super::timeout_response()))?
            .map_err(|error| Box::new(detail_response(error.status(), &error.detail())))?;
        let Some(store) = managed else {
            return Ok(());
        };
        if let Some(key) = auth {
            let access = VectorStoreAccess {
                permissions: self,
                teams: &self.teams,
                session_teams: self.users.as_ref(),
            };
            let assertion = assert_can_access_vector_store(&access, &store, key, None);
            timeout(self.deadline, assertion)
                .await
                .map_err(|_elapsed| Box::new(super::timeout_response()))?
                .map_err(|error| Box::new(detail_response(error.status(), &error.detail())))?;
        }
        data.extend(registration(&store).map_err(|_error| Box::new(internal_error()))?);
        Ok(())
    }
}

fn load_registry(
    state: &ServerState,
) -> Result<(VectorStoreRegistry, Arc<ConfigCredentials>), VectorStoreRegistryError> {
    let credentials = Arc::new(ConfigCredentials::new(
        &state.config.sections.credential_list.credentials,
    ));
    let clock = state.executor.clock;
    let stored: Arc<dyn VectorStoreCredentials> = Arc::<ConfigCredentials>::clone(&credentials);
    let mut registry = VectorStoreRegistry {
        credentials: stored,
        stores: Vec::new(),
        clock: Arc::new(move || epoch_seconds(clock())),
    };
    registry.load_vector_stores_from_config(&state.config.sections.vector_store_registry.stores)?;
    Ok((registry, credentials))
}

pub(super) fn epoch_seconds(seconds: u64) -> DateTime<Utc> {
    i64::try_from(seconds)
        .ok()
        .and_then(|value| DateTime::from_timestamp(value, 0))
        .unwrap_or(DateTime::UNIX_EPOCH)
}

pub(crate) fn registration(store: &ManagedVectorStore) -> Result<Object, serde_json::Error> {
    let mut fields: Object = serde_json::from_value(serde_json::to_value(store)?)?;
    let params = fields.remove("litellm_params");
    fields.retain(|name, _value| {
        matches!(
            name.as_str(),
            "custom_llm_provider" | "litellm_credential_name"
        )
    });
    if let Some(value) = params.filter(|value| !value.is_null()) {
        fields.extend(serde_json::from_value::<Object>(value)?);
    }
    Ok(fields)
}

#[async_trait]
impl ObjectPermissionLookup for Stores {
    fn has_database(&self) -> bool {
        self.database.is_some()
    }

    async fn load_permission(
        &self,
        object_permission_id: &str,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
        let stores = self.teams.database.as_ref().map(|db| PermissionStores {
            normal: db.permission_reader.as_ref(),
            writer: db.permission_writer.as_ref(),
        });
        let source = ObjectPermissionSource {
            cache: self.teams.permission_cache.as_ref(),
            stores,
        };
        get_object_permission(&source, object_permission_id, false).await
    }
}

#[async_trait]
impl ManagedVectorStoreRows for Stores {
    async fn by_uuids(
        &self,
        query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        let failure = |error| VectorStoreRowsFailure {
            source: Box::new(AuthReadError::Repository(error)),
        };
        let db = self
            .database
            .as_ref()
            .ok_or_else(|| failure(DbError::NoDbConnected))?;
        let client = db.client().reader.session().await.map_err(|error| {
            if let DbError::Pool { source } = error {
                failure(DbError::Pool { source })
            } else {
                failure(DbError::NoDbConnected)
            }
        })?;
        let context = ReadContext {
            default_deadline_seconds: self.reads.default_deadline_seconds,
            tracker: Arc::clone(&self.reads.tracker),
            tasks: self.reads.tasks.clone(),
        };
        let rows = open_grant_rows(
            Arc::new(client),
            ManagedVectorStoreTable,
            AuthReadAdapter::VectorStore,
            context,
        );
        rows.by_uuids(query).await
    }
}
