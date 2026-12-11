use super::state::LoginState;
use crate::key_persistence::error::KeyPersistenceError;
use crate::key_persistence::generation::generate_key_helper_fn;
use crate::key_persistence::input::{ArgsMap, GenerateKeyInput};
use crate::key_persistence::settings::{KeyPersistenceSettings, KeyPersistenceState};
use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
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
use betterlite_server_management::password_login::error::{LoginError, rejection};
use betterlite_server_management::password_login::ports::{SessionIssuer, SessionRequest};
use betterlite_server_management::user_update::error::UserUpdateError;
use chrono::Utc;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::future::{Future, ready};

#[async_trait]
impl SessionIssuer for LoginState {
    async fn create(&self, request: &SessionRequest) -> Result<SecretString, LoginError> {
        let input = session_input(request)?;
        let row = self.generate_session(&input).await?;
        match row.get("token") {
            Some(JsonData::String(token)) => Ok(SecretString::from(token.clone())),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => Err(LoginError::from(rejection(
                500,
                "None",
                "The UI session key is missing.",
            ))),
        }
    }
}

impl LoginState {
    async fn generate_session(
        &self,
        input: &GenerateKeyInput,
    ) -> Result<BTreeMap<String, JsonData>, LoginError> {
        let jitter = SystemJitter::try_new()
            .map_err(|_| rejection(500, "None", "Session randomness is unavailable."))?;
        let availability = Availability::default();
        let membership = PostgresKeyMembership {
            client: self.store.as_deref().map(|store| PrismaClient {
                writer: store,
                reader: store,
                availability: &availability,
            }),
        };
        let settings = KeyPersistenceSettings::from_config(&self.server.config);
        persist(self, input, &membership, &settings, &jitter).await
    }
}

async fn persist(
    state: &LoginState,
    input: &GenerateKeyInput,
    membership: &PostgresKeyMembership<'_>,
    settings: &KeyPersistenceSettings,
    jitter: &SystemJitter,
) -> Result<BTreeMap<String, JsonData>, LoginError> {
    let persistence = KeyPersistenceState {
        database: state.store.as_deref(),
        models: None,
        configured: None,
        membership,
        cache: &NoGroups,
        settings,
        ports: WritePorts {
            clock: &SystemWriteClock,
            jitter,
            pause: &TokioPause,
            sink: &WriteFailures,
        },
        clock: KeyClock {
            now: Utc::now(),
            reset: &state.server.config.sections.budget_reset,
            database: &state.zones,
        },
    };
    let cipher = StoredCipher {
        settings: state.server.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    generate_key_helper_fn(&persistence, input, &cipher, &OsNonces)
        .await
        .map_err(session_error)
}
fn session_input(request: &SessionRequest) -> Result<GenerateKeyInput, LoginError> {
    let mut input = GenerateKeyInput::default();
    fill_session(&mut input, request)?;
    Ok(input)
}

fn fill_session(input: &mut GenerateKeyInput, request: &SessionRequest) -> Result<(), LoginError> {
    input.duration = Some(request.duration.clone());
    input.models.clone_from(&request.models);
    input.spend = request.spend;
    input.key_max_budget = request.key_max_budget;
    input.user_id = Some(request.user_id.clone());
    input.team_id = Some(request.team_id.to_owned());
    input.user_role.clone_from(&request.user_role);
    if let Some(metadata) = &request.metadata {
        input.metadata = ArgsMap(Some(serde_json::from_str(&serde_json::to_string(
            metadata,
        )?)?));
    }
    input.allowed_routes = request
        .allowed_routes
        .as_ref()
        .map(|routes| routes.iter().map(|route| (*route).to_owned()).collect())
        .unwrap_or_default();
    Ok(())
}

// UI sessions never request access-group membership, so generation has no group to invalidate.
struct NoGroups;
impl AccessGroupCache for NoGroups {
    fn delete_access_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        ready(Ok(()))
    }
}
struct WriteFailures;
impl FailureSink for WriteFailures {
    fn record(&self, _event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!("UI session database write failed");
        Box::pin(async {})
    }
}

pub(super) fn session_error(error: KeyPersistenceError) -> LoginError {
    if let KeyPersistenceError::RotationAlias(exception) = error {
        return LoginError::Proxy(exception);
    }
    let (status, _) = error.response();
    let failure = status.map_or_else(
        || UserUpdateError::Plain("UI session key generation failed.".to_owned()),
        |code| UserUpdateError::http(code, "UI session key generation failed."),
    );
    LoginError::User(failure)
}
