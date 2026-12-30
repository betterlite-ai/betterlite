use std::sync::Arc;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::password_policy::Settings as PolicySettings;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::columns::UserWrite;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::tool_spend::TokioPause;
use betterlite_db::user_repository::UserRepository;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::AuditTaskSpawner;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use deadpool_postgres::Client;

use crate::key_patch_fields::Row;
use crate::ui_sessions::ports::{BreachScreening, PasswordHashing};
use crate::ui_sessions::postgres::PostgresUiSessions;
use crate::user_update::effects::UserSelector;
use crate::user_update::error::UserUpdateError;

mod effects;
mod silent;

use silent::{NoJitter, SilentSink};

// The host's row-mapping failure, in this crate's own type so its cause stays inspectable.
#[derive(Debug, thiserror::Error)]
pub enum WriteFieldsError {
    #[error("the key payload field {field} is not a column")]
    UnknownKey { field: String },
    #[error("the user payload field {field} is not a column")]
    UnknownUser { field: String },
    #[error("the {field} value does not fit its column")]
    Column { field: &'static str },
}

// The concrete collaborators one /user/update call reaches, resolved per request by the route.
pub struct PostgresUserUpdates {
    pub stores: Option<RoutedStores>,
    pub policy: PolicySettings,
    pub hashing: Arc<dyn PasswordHashing>,
    pub breach: Arc<dyn BreachScreening>,
    pub flags: FeatureFlags,
    pub cipher: StoredCipher<OsNonces, TracingDiagnostics>,
    pub sessions: Option<Arc<PostgresUiSessions>>,
    pub caller_auth: UserAPIKeyAuth,
    pub changed_by: Option<String>,
    pub audit: Option<Arc<AuditEventSink>>,
    pub audit_spawner: Arc<dyn AuditTaskSpawner>,
    pub caller: CallerIdentity,
    pub proxy_admin_name: Option<String>,
    pub invalidation: Option<Arc<AuthInvalidation>>,
    pub spend_layers: Option<Arc<DualCache<LocalMemoryOps>>>,
    pub spend_batch: Arc<SpendCounterScope>,
    // The generated user id for an email-only insert, supplied by the route's constructor.
    pub new_user_id: Arc<dyn Fn() -> String + Send + Sync>,
    // The host's own request-row-to-user-column mapping, so this crate never copies it.
    pub write_fields: fn(&Row) -> Result<UserWrite, WriteFieldsError>,
}

impl PostgresUserUpdates {
    fn database(&self) -> Result<&RoutedStores, UserUpdateError> {
        self.stores
            .as_ref()
            .ok_or_else(|| UserUpdateError::Plain(String::from("Not connected to DB!")))
    }

    const fn ports() -> WritePorts<'static> {
        WritePorts {
            clock: &SystemWriteClock,
            jitter: &NoJitter,
            pause: &TokioPause,
            sink: &SilentSink,
        }
    }

    async fn session(&self) -> Result<Client, UserUpdateError> {
        self.database()?
            .writer
            .session()
            .await
            .map_err(|error| UserUpdateError::Database(Arc::new(error)))
    }

    async fn users(
        &self,
        selector: UserSelector<'_>,
    ) -> Result<Vec<LiteLLMUserTable>, UserUpdateError> {
        // UserRepository(prisma_client) reads prisma_client.db
        let session = self
            .database()?
            .read_target()
            .session()
            .await
            .map_err(|error| UserUpdateError::Database(Arc::new(error)))?;
        let repository = UserRepository {
            db: Some(&session),
            writer_db: None,
            use_writer: false,
        };
        match selector {
            UserSelector::UserId(user_id) => repository
                .find_by_id(user_id)
                .await
                .map(|row| row.into_iter().collect::<Vec<LiteLLMUserTable>>()),
            // LiteLLM's find_many compares user_email exactly; the shared page read's LOWER() also returns other cases.
            UserSelector::Email(email) => {
                repository
                    .find_by_emails(&[email.to_owned()])
                    .await
                    .map(|rows| {
                        rows.into_iter()
                            .filter(|row| row.user_email.as_deref() == Some(email))
                            .collect()
                    })
            }
        }
        .map_err(|error| UserUpdateError::UserRead(Arc::new(error)))
    }
}
