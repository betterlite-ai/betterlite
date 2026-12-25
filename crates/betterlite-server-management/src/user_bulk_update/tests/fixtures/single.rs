use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::password_policy::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::key_user_writes::columns::{UserColumn, UserWrite};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::TrackerSpawner;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::Harness;
use crate::key_patch_fields::Row;
use crate::password_policy::breach::{BreachChecker, HIBP_RANGE_API_BASE, HIBP_TIMEOUT};
use crate::password_policy::hashing::{OsSalts, PasswordHasher};
use crate::ui_sessions::ports::BreachScreening;
use crate::user_bulk_update::postgres::PostgresBulk;
use crate::user_contracts::bulk_update::{BulkUpdateUserRequest, BulkUpdateUserResponse};
use crate::user_update::store::{PostgresUserUpdates, WriteFieldsError};

pub(crate) fn effects(
    store: PostgresStore,
    tasks: TaskTracker,
) -> (PostgresUserUpdates, Arc<BreachChecker>) {
    let proxy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let checker = Arc::new(BreachChecker {
        client: ProxiedClient::outbound(&proxy).unwrap(),
        base: HIBP_RANGE_API_BASE.to_owned(),
        timeout: HIBP_TIMEOUT,
        enabled: false,
    });
    let breach: Arc<dyn BreachScreening> = Arc::<BreachChecker>::clone(&checker);
    let users = PostgresUserUpdates {
        store: Some(Arc::new(store)),
        policy: Settings::default(),
        hashing: Arc::new(PasswordHasher::new(OsSalts, 1)),
        breach,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        cipher: cipher(),
        availability: Availability::default(),
        sessions: None,
        caller_auth: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
        changed_by: None,
        audit: None,
        audit_spawner: Arc::new(TrackerSpawner { tasks }),
        caller: CallerIdentity::default(),
        proxy_admin_name: None,
        invalidation: None,
        spend_layers: None,
        spend_batch: Arc::new(SpendCounterScope::default()),
        new_user_id: Arc::new(|| String::from("inserted")),
        write_fields: columns,
    };
    (users, checker)
}

fn columns(patch: &Row) -> Result<UserWrite, WriteFieldsError> {
    let mut fields = BTreeMap::new();
    for (name, value) in patch {
        let (column, field) = match (name.as_str(), value) {
            ("user_id", JsonData::String(text)) => {
                (UserColumn::UserId, TokenValue::Text(text.clone()))
            }
            ("user_email", JsonData::String(text)) => {
                (UserColumn::UserEmail, TokenValue::Text(text.clone()))
            }
            ("metadata", json) => (UserColumn::Metadata, TokenValue::Json(json.clone())),
            _ => {
                return Err(WriteFieldsError::UnknownUser {
                    field: name.clone(),
                });
            }
        };
        fields.insert(column, field);
    }
    Ok(UserWrite(fields))
}

fn cipher() -> StoredCipher<OsNonces, TracingDiagnostics> {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("bulk-update-test-key")),
            algorithm: Algorithm::Aes256Gcm,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) async fn run(
    backend: &PostgresBulk<'_>,
    request: &BulkUpdateUserRequest,
) -> BulkUpdateUserResponse {
    use crate::user_bulk_update::{BulkContext, bulk_user_update};
    use crate::user_update::service::{UpdateCaller, UpdateSettings};
    use betterlite_config::sections::budget_reset::BudgetResetSettings;
    use betterlite_config::sections::user_update::Settings as UpdateConfig;
    use chrono::Utc;
    use jiff::tz::TimeZoneDatabase;
    let harness = Harness::new(0);
    let config = UpdateConfig::default();
    let reset = BudgetResetSettings::default();
    let zones = TimeZoneDatabase::none();
    let context = BulkContext {
        caller: UpdateCaller {
            caller: &harness.caller,
            changed_by: None,
            password_prevalidated: false,
        },
        settings: UpdateSettings {
            config: &config,
            budget_reset: &reset,
            now: Utc::now(),
            database: &zones,
        },
        effects: backend,
    };
    bulk_user_update(request, &context).await.unwrap()
}
