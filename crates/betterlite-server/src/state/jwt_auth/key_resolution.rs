use std::fmt::Display;
use std::future::{Future, ready};
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_cache::{WriteOptions, WriteTtl};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_key_lookup::jwt::{DatabaseJwtMappings, JwtMappingSource};
use betterlite_auth::jwt_key_resolution::ports::{
    KeyCreator, MappingCache, MappingWrite, MappingWriteError, NewKey, NewMapping,
};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::errors::{DbError as NativeDbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::TokioPause;
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::access_group_sync::cache::AccessGroupCache;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_policy_fields::KeyClock;
use chrono::Utc;
use deadpool_postgres::Client;
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::app::spend::cli_writer_store;
use crate::auth::master_database_auth::{MissingResolver, resolver_for};
use crate::key_persistence::generation::generate_key_helper_fn;
use crate::key_persistence::settings::{KeyPersistenceSettings, KeyPersistenceState};
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as KeySlot;
use crate::state::central_auth_checks::build::{GatewayCache, tracker};
use crate::state::end_user_identity::production_cache;
use crate::state::jwt_key_resolution::{Services, generate_input};

// The composition B766's slot waits for: mapping needs a real source, cache and identity, and auto-registration the key and row writes.
pub(super) async fn install(state: &Arc<ServerState>) -> Result<(), Box<AuthFailure>> {
    let cache = KeySlot::composed(&state.auth_key_lookup)
        .map(|ports| Arc::clone(&ports.cache))
        .or_else(|| production_cache(&state.config.sections.auth_cache))
        .ok_or_else(|| errors::missing("the JWT key mapping cache could not be built"))?;
    let identity: Arc<dyn MasterKeyResolver> = resolver_for(state)
        .await
        .unwrap_or_else(|| Arc::new(MissingResolver));
    let services = Services {
        source: source(state),
        cache: Arc::new(MappingCacheAdapter { cache }),
        identity,
        keys: Arc::new(PersistenceKeys {
            state: Arc::clone(state),
        }),
        mappings: Arc::new(TableWrites {
            store: cli_writer_store(state),
        }),
    };
    state
        .jwt_key_resolution
        .services
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert(Arc::new(services));
    Ok(())
}

fn source(state: &Arc<ServerState>) -> Option<Arc<dyn JwtMappingSource>> {
    let store = cli_writer_store(state)?;
    Some(Arc::new(DatabaseJwtMappings {
        reader: store.as_ref().clone(),
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::new(tracker()),
        tasks: state.auth_key_lookup.tasks.clone(),
    }))
}

// The mapping cache keys hold the token hash or the no-mapping sentinel as plain strings, as LiteLLM's raw cache does.
struct MappingCacheAdapter {
    cache: Arc<GatewayCache>,
}

#[async_trait]
impl MappingCache for MappingCacheAdapter {
    async fn get(&self, key: &str) -> Option<String> {
        match self.cache.async_get(key, false).await {
            Some(Json::Text(text)) => Some(text),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        }
    }

    async fn set(&self, key: &str, value: &str, ttl: f64) -> Result<(), AuthFailure> {
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds: ttl }),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache
            .async_set(Some(key), &value, options)
            .await
            .map_err(failure)
    }

    async fn delete(&self, key: &str) -> Result<(), AuthFailure> {
        self.cache
            .async_delete_keys(&[key.to_owned()])
            .await
            .map_err(failure)
    }
}

// generate_key_helper_fn with LiteLLM's auto-registration arguments: a key-table row and no router.
struct PersistenceKeys {
    state: Arc<ServerState>,
}

#[async_trait]
impl KeyCreator for PersistenceKeys {
    async fn create(&self, request: NewKey<'_>) -> Result<SecretString, AuthFailure> {
        let store = cli_writer_store(&self.state)
            .ok_or_else(|| failure("JWT auto-registration needs a database"))?;
        let availability = Availability::default();
        let prisma = PrismaClient {
            writer: store.as_ref(),
            reader: store.as_ref(),
            availability: &availability,
        };
        let membership = PostgresKeyMembership {
            client: Some(prisma),
        };
        let settings = KeyPersistenceSettings::from_config(&self.state.config);
        let timezone = TimeZoneDatabase::from_env();
        let jitter = SystemJitter::try_new().map_err(failure)?;
        let persistence = KeyPersistenceState {
            database: Some(store.as_ref()),
            models: None,
            configured: None,
            membership: &membership,
            cache: &NoGroups,
            settings: &settings,
            ports: WritePorts {
                clock: &SystemWriteClock,
                jitter: &jitter,
                pause: &TokioPause,
                sink: &KeyFailures,
            },
            clock: KeyClock {
                now: Utc::now(),
                reset: &self.state.config.sections.budget_reset,
                database: &timezone,
            },
        };
        generated_token(&self.state, &persistence, &request)
            .await
            .map_err(|error| *error)
    }
}

async fn generated_token(
    state: &ServerState,
    persistence: &KeyPersistenceState<'_, PostgresKeyMembership<'_>, NoGroups>,
    request: &NewKey<'_>,
) -> Result<SecretString, Box<AuthFailure>> {
    let cipher = StoredCipher {
        settings: state.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    let row = generate_key_helper_fn(persistence, &generate_input(request), &cipher, &OsNonces)
        .await
        .map_err(|error| Box::new(failure(error)))?;
    let Some(JsonData::String(token)) = row.get("token") else {
        return Err(Box::new(failure(
            "the auto-registered JWT key was persisted without a token",
        )));
    };
    Ok(SecretString::from(token.clone()))
}

// An auto-registered key has no access groups, so the sync this generator runs never reaches its collaborators.
struct NoGroups;

impl AccessGroupCache for NoGroups {
    fn delete_access_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        ready(Ok(()))
    }
}

struct KeyFailures;

impl FailureSink for KeyFailures {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(
            call = event.call_type.as_str(),
            "the JWT auto-registered key could not be persisted"
        );
        Box::pin(async {})
    }
}

// _auto_register_jwt_mapping's row write and its orphan cleanup, over the pinned table.
struct TableWrites {
    store: Option<Arc<PostgresStore>>,
}

const MAPPING_INSERT: &str = "INSERT INTO \"LiteLLM_JWTKeyMapping\" (\"id\",\"jwt_issuer\",\"jwt_claim_name\",\"jwt_claim_value\",\"token\",\"created_by\",\"updated_by\") VALUES ($1,$2,$3,$4,$5,$6,$7)";
const KEY_DELETE: &str = "DELETE FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = $1";

#[async_trait]
impl MappingWrite for TableWrites {
    async fn create(&self, mapping: NewMapping<'_>) -> Result<(), MappingWriteError> {
        let client = self.client().await?;
        let id = Uuid::new_v4().to_string();
        let params: &[&(dyn ToSql + Sync)] = &[
            &id,
            &mapping.jwt_issuer,
            &mapping.jwt_claim_name,
            &mapping.jwt_claim_value,
            &mapping.token,
            &mapping.created_by,
            &mapping.updated_by,
        ];
        client
            .execute(MAPPING_INSERT, params)
            .await
            .map_err(|error| write_failure(&backend(error)))?;
        Ok(())
    }

    async fn delete_key(&self, token_hash: &str) -> Result<(), MappingWriteError> {
        let client = self.client().await?;
        client
            .execute(KEY_DELETE, &[&token_hash])
            .await
            .map_err(|error| write_failure(&backend(error)))?;
        Ok(())
    }
}

impl TableWrites {
    async fn client(&self) -> Result<Client, MappingWriteError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| MappingWriteError::message("No connected db.".to_owned()))?;
        store.session().await.map_err(|error| write_failure(&error))
    }
}

// B757 answers an unreachable database with 503; any other write failure stays an ordinary auth error.
fn write_failure(source: &NativeDbError) -> MappingWriteError {
    let error_type = if is_native_transport_error(source) {
        ErrorType::Connect
    } else {
        ErrorType::Prisma
    };
    MappingWriteError {
        message: source.to_string(),
        database: Some(Box::new(DbError {
            error_type,
            message: source.to_string(),
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        })),
    }
}

fn failure<Error>(error: Error) -> AuthFailure
where
    Error: Display,
{
    AuthFailure::Other {
        message: error.to_string(),
        param: None,
    }
}
