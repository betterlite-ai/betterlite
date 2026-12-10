use super::audit::build;
use super::deletion::Deletion;
use betterlite_db::budget_permission_rows::JsonData;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::key_user_writes::retry::{SystemWriteClock, WriteClock};
use betterlite_db::migration_ledger::lock::{JitterSource, LockError, SystemJitter};
use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, OsNonces, StoredCipher};
use betterlite_server_management::bulk_team_removal::error::BulkRemovalError;
use betterlite_server_management::bulk_user_routes::{BulkUsers, Call, Failure};
use betterlite_server_management::bulk_user_write::error::BulkWriteError;
use betterlite_server_management::bulk_user_write::ports::{
    MemberSpendInvalidation, MetadataFold, MetadataLimits,
};
use betterlite_server_management::user_bulk_delete::error::UserBatchError;
use betterlite_server_management::user_contracts::bulk_delete::{
    BulkDeleteUserRequest, UserDeleteResult,
};
use betterlite_server_management::user_contracts::bulk_new::{
    BulkNewUserItem, BulkNewUserResponse,
};

use betterlite_server_management::key_policy_fields::KeyClock;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use uuid::Uuid;

use super::Backend;
use super::collaborators::Creation;
use super::error::{BackendError, TimezoneFailure};
use crate::key_persistence::metadata::{MetadataLimits as KeyLimits, metadata_json_with_limits};
use crate::state::auth_key_lookup::Slot;

// The environment inputs the bulk routes resolve once at mount instead of reading them per request.
pub(super) struct Dependencies {
    pub(super) now: fn() -> DateTime<Utc>,
    pub(super) new_id: fn() -> Uuid,
    pub(super) nonces: SharedNonces,
    pub(super) timezone: Result<TimeZoneDatabase, TimezoneFailure>,
    pub(super) write_clock: Arc<dyn WriteClock>,
    pub(super) jitter: fn() -> Result<Arc<dyn JitterSource>, LockError>,
}

impl Dependencies {
    // TZDIR is read once at mount, so the load failure is reported at the first route that needs the database.
    pub(super) fn timezone_database(&self) -> Result<&TimeZoneDatabase, TimezoneFailure> {
        self.timezone.as_ref().map_err(Clone::clone)
    }

    pub(super) fn from_environment(environment: &BTreeMap<String, String>) -> Self {
        Self {
            now: Utc::now,
            new_id: Uuid::new_v4,
            nonces: SharedNonces(Arc::new(OsNonces)),
            timezone: timezone(environment),
            write_clock: Arc::new(SystemWriteClock),
            jitter: seeded_jitter,
        }
    }
}

// TZDIR is the only environment input jiff's database lookup reads; without it, or with it empty, the bundled data stands in.
fn timezone(environment: &BTreeMap<String, String>) -> Result<TimeZoneDatabase, TimezoneFailure> {
    let configured = environment.get("TZDIR").filter(|value| !value.is_empty());
    let Some(directory) = configured else {
        return Ok(TimeZoneDatabase::bundled());
    };
    TimeZoneDatabase::from_dir(directory).map_err(|source| TimezoneFailure {
        directory: directory.clone(),
        source,
    })
}

// Key generation seeds its retry jitter per key, so the OS failure stays a LockError for the caller to report.
fn seeded_jitter() -> Result<Arc<dyn JitterSource>, LockError> {
    let jitter: Arc<dyn JitterSource> = Arc::new(SystemJitter::try_new()?);
    Ok(jitter)
}

// StoredCipher takes its nonce source by value, so one shared source is wrapped instead of cloned.
#[derive(Clone)]
pub(super) struct SharedNonces(pub(super) Arc<dyn NonceSource + Send + Sync>);

impl NonceSource for SharedNonces {
    fn fill(&self, nonce: &mut [u8]) -> Result<(), SecretError> {
        self.0.fill(nonce)
    }
}

impl Backend {
    // betterlite composes no production audit callback registry, so configured destinations are refused, never dropped.
    fn reject_configured_audit(&self) -> Result<(), Failure<BackendError>> {
        let settings = &self.server.config.sections.audit_events;
        if settings.audit_log_callbacks.is_empty() || !settings.is_audit_logging_enabled(None) {
            return Ok(());
        }
        tracing::error!(callbacks = ?settings.audit_log_callbacks, "unsupported audit callbacks");
        Err(Failure::Exception(BackendError::AuditCallbacks))
    }

    async fn invalidation(&self) -> Result<Arc<AuthInvalidation>, Failure<BackendError>> {
        Slot::install(&self.server)
            .await
            .ok_or(Failure::Exception(BackendError::Unavailable))?;
        self.server
            .auth_key_lookup
            .invalidation
            .get()
            .map(Arc::clone)
            .ok_or(Failure::Exception(BackendError::Unavailable))
    }
}

#[async_trait]
impl BulkUsers for Backend {
    type Error = BackendError;

    async fn create(
        &self,
        users: &[BulkNewUserItem],
        call: &Call<'_>,
    ) -> Result<BulkNewUserResponse, Failure<Self::Error>> {
        self.reject_configured_audit()?;
        let invalidation = self.invalidation().await?;
        let context = Creation {
            backend: self,
            invalidation: &invalidation,
        };
        let database = self
            .dependencies
            .timezone_database()
            .map_err(BackendError::Timezone)
            .map_err(Failure::Exception)?;
        let clock = KeyClock {
            now: (self.dependencies.now)(),
            reset: &self.server.config.sections.budget_reset,
            database,
        };
        let creation = context.prepare(call, clock)?;
        creation.run(users).await
    }

    async fn delete(
        &self,
        data: &BulkDeleteUserRequest,
        call: &Call<'_>,
        changed_by: Option<&str>,
    ) -> Result<Vec<UserDeleteResult>, Failure<Self::Error>> {
        self.reject_configured_audit()?;
        let invalidation = self.invalidation().await?;
        let audits = build(self, call.tasks);
        let jwt = DatabaseJwtMappings {
            reader: self.store.as_ref().clone(),
            default_deadline_seconds: self
                .server
                .config
                .sections
                .database_failures
                .deadline_seconds,
            tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            tasks: call.tasks.clone(),
        };
        let deletion = Deletion {
            backend: self,
            audits,
            jwt,
            invalidation: &invalidation,
        };
        deletion.run(data, call, changed_by).await
    }
}

pub(super) fn delete_error(error: UserBatchError) -> Failure<BackendError> {
    match error {
        UserBatchError::Problem(problem)
        | UserBatchError::Removal(BulkRemovalError::Problem(problem)) => Failure::Problem(problem),
        other @ (UserBatchError::Removal(_)
        | UserBatchError::Database(_)
        | UserBatchError::UserRecord(_)
        | UserBatchError::KeyRecord(_)
        | UserBatchError::Jwt(_)
        | UserBatchError::Archive(_)
        | UserBatchError::Invalidation(_)
        | UserBatchError::Audit(_)
        | UserBatchError::Encode(_)
        | UserBatchError::MissingRow) => Failure::Exception(BackendError::Delete(other)),
    }
}

impl MetadataFold for Creation<'_> {
    fn metadata_json(
        &self,
        metadata: Option<&BTreeMap<String, JsonData>>,
        limits: MetadataLimits<'_>,
    ) -> Result<String, BulkWriteError> {
        let cipher = StoredCipher {
            settings: self.backend.server.config.general_settings.cipher.clone(),
            nonces: self.backend.dependencies.nonces.clone(),
            diagnostics: TracingDiagnostics,
        };
        metadata_json_with_limits(
            metadata,
            KeyLimits {
                model_rpm_limit: limits.model_rpm_limit,
                model_tpm_limit: limits.model_tpm_limit,
                mcp_rpm_limit: limits.mcp_rpm_limit,
                tag_rpm_limit: limits.tag_rpm_limit,
                guardrails: limits.guardrails,
                policies: limits.policies,
                prompts: limits.prompts,
            },
            &cipher,
        )
        .map_err(|source| BulkWriteError::Payload { source })
    }
}

#[async_trait]
impl MemberSpendInvalidation for Creation<'_> {
    async fn invalidate(&self, user_id: &str, team_id: &str) -> Result<(), BulkWriteError> {
        self.invalidation
            .invalidate_team_member_spend(
                &MembershipInflight::<()>::default(),
                user_id,
                team_id,
                None,
            )
            .await
            .map_err(|error| BulkWriteError::Payload {
                source: serde_json::Error::io(io::Error::other(error)),
            })
    }
}
