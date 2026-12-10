use std::sync::Arc;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::password_policy::Settings as PolicySettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::columns::UserWrite;
use betterlite_db::key_user_writes::retry::{FailureSink as WriteFailureSink, SystemWriteClock};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::TokioPause;
use betterlite_db::user_repository::UserRepository;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::AuditTaskSpawner;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::AuditEventSink;

use crate::ui_sessions::ports::{BreachScreening, PasswordHashing};
use crate::ui_sessions::postgres::PostgresUiSessions;
use crate::user_update::effects::UserUpdateEffects;
use crate::user_update::error::UserUpdateError;

mod effects;
mod silent;

use silent::{NoJitter, SilentSink};

// The concrete collaborators one /user/update call reaches, resolved per request by the route.
pub struct PostgresUserUpdates {
    pub store: Option<Arc<PostgresStore>>,
    pub policy: PolicySettings,
    pub hashing: Arc<dyn PasswordHashing>,
    pub breach: Arc<dyn BreachScreening>,
    pub flags: FeatureFlags,
    pub cipher: StoredCipher<OsNonces, TracingDiagnostics>,
    pub availability: Availability,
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
    // The host's own request-row-to-user-column mapping, so this crate never copies it.
    pub write_fields: fn(&crate::key_patch_fields::Row) -> Result<UserWrite, String>,
}

impl PostgresUserUpdates {
    fn database(&self) -> Result<&Arc<PostgresStore>, UserUpdateError> {
        self.store.as_ref().ok_or_else(not_connected)
    }

    fn ports(&self) -> WritePorts<'_> {
        WritePorts {
            clock: &SystemWriteClock,
            jitter: &NoJitter,
            pause: &TokioPause,
            sink: &SilentSink,
        }
    }

    async fn row_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserUpdateError> {
        let session = self.database()?.session().await.map_err(plain)?;
        let repository = UserRepository {
            db: Some(&session),
            writer_db: None,
            use_writer: false,
        };
        repository.find_by_id(user_id).await.map_err(plain)
    }

    async fn rows_by_email(&self, email: &str) -> Result<Vec<LiteLLMUserTable>, UserUpdateError> {
        let session = self.database()?.session().await.map_err(plain)?;
        let repository = UserRepository {
            db: Some(&session),
            writer_db: None,
            use_writer: false,
        };
        repository
            .find_by_emails(&[email.to_owned()])
            .await
            .map_err(plain)
    }
}

fn not_connected() -> UserUpdateError {
    UserUpdateError::Plain(String::from("Not connected to DB!"))
}

fn plain<E>(error: E) -> UserUpdateError
where
    E: std::fmt::Display,
{
    UserUpdateError::Plain(error.to_string())
}
