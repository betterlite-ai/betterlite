use super::{error::RouteError, input::generate_input};
use crate::key_persistence::generation::generate_key_helper_fn;
use crate::key_persistence::settings::{KeyPersistenceSettings, KeyPersistenceState};
use crate::state::ServerState;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::tool_spend::TokioPause;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::access_group_sync::cache::AccessGroupCache;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::user_management::fields::Fields;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use std::future::{Future, ready};

pub(super) async fn generate(
    state: &ServerState,
    stores: &RoutedStores,
    fields: &Fields,
) -> Result<Fields, RouteError> {
    let input = generate_input(fields)?;
    let membership = PostgresKeyMembership {
        client: Some(stores.client()),
    };
    let settings = KeyPersistenceSettings::from_config(&state.config);
    let zones = TimeZoneDatabase::from_env();
    let jitter = SystemJitter::try_new()?;
    let persistence = KeyPersistenceState {
        database: Some(stores.writer.as_ref()),
        models: None,
        configured: None,
        membership: &membership,
        cache: &CreationPorts,
        settings: &settings,
        ports: WritePorts {
            clock: &SystemWriteClock,
            jitter: &jitter,
            pause: &TokioPause,
            sink: &CreationPorts,
        },
        clock: KeyClock {
            now: Utc::now(),
            reset: &state.config.sections.budget_reset,
            database: &zones,
        },
    };
    let cipher = StoredCipher {
        settings: state.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    Ok(generate_key_helper_fn(&persistence, &input, &cipher, &OsNonces).await?)
}

struct CreationPorts;
impl AccessGroupCache for CreationPorts {
    fn delete_access_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        ready(Ok(()))
    }
}
impl FailureSink for CreationPorts {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(error = %event.error, "/user/new persistence failed");
        Box::pin(ready(()))
    }
}
