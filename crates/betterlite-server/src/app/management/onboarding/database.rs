use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::keys::InvalidationKey;
use betterlite_auth::auth_invalidation::ports::AuthInvalidationCache as _;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::migration_ledger::lock::{LockError, SystemJitter};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::TokioPause;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::access_group_sync::cache::AccessGroupCache;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_access::error::DetailShape;
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::onboarding_routes::Backend;
use betterlite_server_management::onboarding_routes::error::OnboardingError;
use betterlite_server_management::onboarding_routes::store::Accounts;
use betterlite_server_management::password_login::error::{LoginError, rejection};
use betterlite_server_management::password_login::ports::SessionRequest;
use betterlite_server_management::ui_sessions::error::{StoreError, UiSessionError};
use betterlite_server_management::ui_sessions::ports::SessionEviction;
use betterlite_server_management::ui_sessions::postgres::PostgresUiSessions;
use betterlite_server_management::ui_sessions::revoke::Revocation;
use betterlite_server_management::user_invitation::InvitationRecord;
use betterlite_server_management::user_update::error::UserUpdateError;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;

use crate::invitation_routes::store::{
    InvitationStore as _, InvitationStoreError, PostgresInvitations,
};
use crate::key_persistence::Row;
use crate::key_persistence::error::KeyPersistenceError;
use crate::key_persistence::generation::generate_key_helper_fn;
use crate::key_persistence::input::GenerateKeyInput;
use crate::key_persistence::settings::{KeyPersistenceSettings, KeyPersistenceState};
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

pub(crate) struct Database {
    server: Arc<ServerState>,
    invitations: PostgresInvitations,
    sessions: PostgresUiSessions,
    settings: KeyPersistenceSettings,
    cipher: StoredCipher<OsNonces, TracingDiagnostics>,
    zones: TimeZoneDatabase,
    jitter: Result<SystemJitter, Arc<LockError>>,
    availability: Availability,
}

impl Database {
    pub(crate) fn build(server: &Arc<ServerState>, store: &Arc<PostgresStore>) -> Self {
        let config = &server.config;
        Self {
            server: Arc::clone(server),
            invitations: PostgresInvitations {
                store: store.as_ref().clone(),
            },
            sessions: PostgresUiSessions {
                store: Arc::clone(store),
            },
            settings: KeyPersistenceSettings::from_config(config),
            cipher: StoredCipher {
                settings: config.general_settings.cipher.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            zones: TimeZoneDatabase::bundled(),
            jitter: SystemJitter::try_new().map_err(Arc::new),
            availability: Availability::default(),
        }
    }

    // the onboarding session and the SSO dashboard key both answer the minted token alone
    pub(crate) async fn issue(&self, input: &GenerateKeyInput) -> Result<SecretString, LoginError> {
        let mut row = self.generate(input).await?;
        let Some(JsonData::String(token)) = row.remove("token") else {
            return Err(LoginError::from(rejection(
                500,
                "None",
                "Missing UI session key",
            )));
        };
        Ok(SecretString::from(token))
    }

    async fn generate(&self, input: &GenerateKeyInput) -> Result<Row, LoginError> {
        let store = self.sessions.store.as_ref();
        let jitter = self
            .jitter
            .as_ref()
            .map_err(|error| UiSessionError::from(StoreError::new(Arc::clone(error), false)))?;
        let persistence = KeyPersistenceState {
            database: Some(store),
            models: None,
            configured: None,
            membership: &PostgresKeyMembership {
                client: Some(PrismaClient {
                    writer: store,
                    reader: store,
                    availability: &self.availability,
                }),
            },
            cache: self,
            settings: &self.settings,
            ports: WritePorts {
                clock: &SystemWriteClock,
                jitter,
                pause: &TokioPause,
                sink: self,
            },
            clock: KeyClock {
                now: Utc::now(),
                reset: &self.server.config.sections.budget_reset,
                database: &self.zones,
            },
        };
        generate_key_helper_fn(&persistence, input, &self.cipher, &OsNonces)
            .await
            .map_err(mint_error)
    }
}

impl Backend for Database {
    async fn invitation(&self, id: &str) -> Result<Option<InvitationRecord>, OnboardingError> {
        self.invitations.info(id).await.map_err(|error| match error {
            InvitationStoreError::Read(source)
            | InvitationStoreError::Update(source)
            | InvitationStoreError::Delete(source) => OnboardingError::Database(source),
            InvitationStoreError::Create(source) => {
                tracing::error!(%source, "unexpected invitation creation failure during lookup");
                OnboardingError::NoDatabase
            }
        })
    }

    fn writer(&self) -> &impl Accounts {
        self.sessions.store.as_ref()
    }

    fn revocation(&self) -> Revocation<'_> {
        Revocation {
            sessions: Some(&self.sessions),
            archive: Some(&self.sessions),
            eviction: Some(self),
        }
    }

    async fn mint(&self, request: &SessionRequest) -> Result<SecretString, LoginError> {
        // Onboarding uses the default key operation, empty aliases and config, and no login metadata.
        let defaults = GenerateKeyInput::default();
        let input = GenerateKeyInput {
            user_id: Some(request.user_id.clone()),
            user_role: request.user_role.clone(),
            team_id: Some(request.team_id.to_owned()),
            duration: Some(request.duration.clone()),
            key_max_budget: request.key_max_budget,
            spend: request.spend,
            models: request.models.clone(),
            ..defaults
        };
        self.issue(&input).await
    }
}

pub(super) fn mint_error(error: KeyPersistenceError) -> LoginError {
    match error.response() {
        (Some(status), Some(DetailShape::Error)) => {
            LoginError::User(UserUpdateError::http_error(status, &error.to_string()))
        }
        (Some(status), Some(DetailShape::Text)) => {
            LoginError::User(UserUpdateError::http(status, &error.to_string()))
        }
        (None, _) | (Some(_), None) => {
            LoginError::Store(UiSessionError::from(StoreError::new(error, false)))
        }
    }
}

// The key lookup can install its own cache after the public router has been mounted.
#[async_trait]
impl SessionEviction for Database {
    async fn evict(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        if let Some(keys) = Slot::composed(&self.server.auth_key_lookup) {
            keys.invalidation
                .delete_cache_key_objects(hashed_tokens)
                .await;
        }
        self.server
            .shared
            .auth_cache
            .async_delete_keys(hashed_tokens)
            .await
            .map_err(|error| UiSessionError::from(StoreError::new(error, false)))
    }
}

impl AccessGroupCache for Database {
    async fn delete_access_group(&self, access_group_id: &str) -> Result<(), InvalidationError> {
        let key = InvalidationKey::AccessGroupId(access_group_id).render();
        self.server.shared.auth_cache.delete_async(&key).await
    }
}

impl FailureSink for Database {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(
            call = event.call_type.as_str(),
            "onboarding session write failed"
        );
        Box::pin(async {})
    }
}
