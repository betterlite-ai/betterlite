use super::sdk::{studio, transport::Clients};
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
use betterlite_core::api::managed_store_access::assertion::assert_can_access_vector_store;
use betterlite_core::api::managed_store_access::lookup::{
    ManagedStoreLookup, get_managed_vector_store,
};
use betterlite_core::api::vector_store_access::VectorStoreAccess;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_core::api::vector_store_registry::error::VectorStoreRegistryError;
use betterlite_core::api::vector_store_registry::store::VectorStoreCredentials;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::studio_dispatch::file_search::FileSearch;
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use jiff::tz::TimeZone;
use std::{sync::Arc, time::Duration};
use thiserror::Error;
use tokio::time::timeout;
use uuid::Uuid;

use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_management_read::database::PostgresVectorDatabase;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::central_auth_checks::build::{GatewayCache, stores::permission_store, tracker};
use crate::state::end_user_identity::{production_cache, user_lookup};

mod credentials;
pub(crate) use credentials::ConfigCredentials;

#[derive(Debug, Error)]
pub(crate) enum RegistryError {
    #[error(transparent)]
    Configuration(#[from] VectorStoreRegistryError),
    #[error("could not initialize vector store access checks")]
    Access,
}

pub(crate) struct Stores {
    pub(super) clients: Clients,
    pub(super) studio: FileSearch,
    pub(crate) registry: VectorStoreRegistry,
    pub(crate) database: Option<PostgresVectorDatabase>,
    pub(crate) credentials: Arc<ConfigCredentials>,
    pub(crate) next_id: fn() -> Uuid,
    pub(crate) deadline: Duration,
    pub(crate) teams: Arc<TeamLookup>,
    pub(crate) users: Arc<UserLookup>,
    pub(crate) cache: Arc<GatewayCache>,
    reads: ReadContext,
}

impl Stores {
    #[rustfmt::skip]
    pub(crate) fn new(state: &Arc<ServerState>, db: Option<RoutedStores>) -> Result<Self, RegistryError> {
        let (registry, credentials) = load_registry(state)?;
        let tasks = &state.auth_key_lookup.tasks;
        let settings = &state.end_user_identity.validation.settings;
        let cache = Slot::composed(&state.auth_key_lookup)
            .map(|ports| Arc::clone(&ports.cache))
            .or_else(|| production_cache(&settings.cache))
            .ok_or(RegistryError::Access)?;
        let users = user_lookup(db.as_ref(), &cache, settings, tasks).ok_or(RegistryError::Access)?;
        let mut teams = empty_team_lookup();
        if let Some(stores) = &db {
            teams = team_lookup(stores, settings.deadline_seconds, tasks.clone());
            if let Some(database) = &mut teams.database {
                let reader: Arc<dyn ObjectPermissionStore> = Arc::new(permission_store(stores, settings, tasks, false));
                let writer: Arc<dyn ObjectPermissionStore> = Arc::new(permission_store(stores, settings, tasks, true));
                database.permission_reader = reader;
                database.permission_writer = writer;
            }
            teams.permission_cache = Arc::<GatewayCache>::clone(&cache);
        }
        Ok(Self {
            registry,
            clients: Clients::default(),
            studio: FileSearch {
                settings: studio::settings(&state.config, &state.shared.environment),
                local: LocalTimeContext { zone: TimeZone::UTC },
            },
            database: db.map(|stores| PostgresVectorDatabase { stores }),
            credentials: Arc::clone(&credentials),
            next_id: state.executor.next_id,
            deadline: Duration::try_from_secs_f64(state.config.sections.database_failures.deadline_seconds).unwrap_or(Duration::MAX),
            teams: Arc::new(teams),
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
                teams: self.teams.as_ref(),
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

#[rustfmt::skip]
pub(crate) fn load_registry(state: &ServerState) -> Result<(VectorStoreRegistry, Arc<ConfigCredentials>), VectorStoreRegistryError> {
    let credentials = Arc::new(ConfigCredentials(state.config.sections.credential_list.credentials.clone()));
    let clock = Arc::clone(&state.virtual_key_auth.clock);
    let stored: Arc<dyn VectorStoreCredentials> = Arc::<ConfigCredentials>::clone(&credentials);
    let mut registry = VectorStoreRegistry { credentials: stored, stores: Vec::new(), clock: Arc::new(move || clock.now()) };
    registry.load_vector_stores_from_config(&state.config.sections.vector_store_registry.stores)?;
    Ok((registry, credentials))
}

#[rustfmt::skip]
pub(crate) fn registration(store: &ManagedVectorStore) -> Result<Object, serde_json::Error> {
    let mut fields: Object = serde_json::from_value(serde_json::to_value(store)?)?;
    let params = fields.remove("litellm_params");
    fields.retain(|name, _value| matches!(name.as_str(), "custom_llm_provider" | "litellm_credential_name"));
    if let Some(value) = params.filter(|value| !value.is_null()) {
        fields.extend(serde_json::from_value::<Object>(value)?);
    }
    Ok(fields)
}

// the database reads and the permission lookup the attached-file routes take from these stores
pub(crate) struct FileAccess {
    database: Option<PostgresVectorDatabase>,
    teams: Arc<TeamLookup>,
    reads: ReadContext,
}

impl Stores {
    pub(crate) fn file_access(&self) -> FileAccess {
        FileAccess {
            database: self.database.as_ref().map(|held| PostgresVectorDatabase {
                stores: held.stores.clone(),
            }),
            teams: Arc::clone(&self.teams),
            reads: ReadContext {
                default_deadline_seconds: self.reads.default_deadline_seconds,
                tracker: Arc::clone(&self.reads.tracker),
                tasks: self.reads.tasks.clone(),
            },
        }
    }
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
        load_permission(&self.teams, object_permission_id).await
    }
}

#[async_trait]
impl ObjectPermissionLookup for FileAccess {
    fn has_database(&self) -> bool {
        self.database.is_some()
    }

    async fn load_permission(
        &self,
        object_permission_id: &str,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
        load_permission(&self.teams, object_permission_id).await
    }
}

async fn load_permission(
    teams: &TeamLookup,
    object_permission_id: &str,
) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
    let stores = teams.database.as_ref().map(|db| PermissionStores {
        normal: db.permission_reader.as_ref(),
        writer: db.permission_writer.as_ref(),
    });
    let source = ObjectPermissionSource {
        cache: teams.permission_cache.as_ref(),
        stores,
    };
    get_object_permission(&source, object_permission_id, false).await
}

#[async_trait]
impl ManagedVectorStoreRows for Stores {
    async fn by_uuids(
        &self,
        query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        managed_rows(self.database.as_ref(), &self.reads, query).await
    }
}

#[async_trait]
impl ManagedVectorStoreRows for FileAccess {
    async fn by_uuids(
        &self,
        query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        managed_rows(self.database.as_ref(), &self.reads, query).await
    }
}

async fn managed_rows(
    database: Option<&PostgresVectorDatabase>,
    reads: &ReadContext,
    query: ManagedRowsQuery,
) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
    let failure = |error| VectorStoreRowsFailure {
        source: Box::new(AuthReadError::Repository(error)),
    };
    let db = database.ok_or_else(|| failure(DbError::NoDbConnected))?;
    let client = db.stores.read_target().session().await.map_err(|error| {
        if let DbError::Pool { source } = error {
            failure(DbError::Pool { source })
        } else {
            failure(DbError::NoDbConnected)
        }
    })?;
    let context = ReadContext {
        default_deadline_seconds: reads.default_deadline_seconds,
        tracker: Arc::clone(&reads.tracker),
        tasks: reads.tasks.clone(),
    };
    let rows = open_grant_rows(
        Arc::new(client),
        ManagedVectorStoreTable,
        AuthReadAdapter::VectorStore,
        context,
    );
    rows.by_uuids(query).await
}
