use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_auth::resolved_key::factories::{SystemPrincipal, system_principal};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_regenerate::ports::Regenerated;
use betterlite_server_management::key_rotation::INTERNAL_JOBS_SERVICE_ACCOUNT;
use betterlite_server_management::key_rotation::manager::KeyRotationManager;
use betterlite_server_management::key_rotation::ports::{
    KeyRegenerator, RotationLock, SystemRotationClock,
};
use betterlite_server_management::key_rotation::postgres::PostgresRotationStore;
use betterlite_server_management::key_rotation::registration::{
    Registration, register, spawn_rotation,
};
use jiff::tz::TimeZoneDatabase;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::events::RotatedSink;
use super::run;
use super::wiring::{self, Collaborators};
use crate::state::ServerState;

// proxy_server's KEY ROTATION block: true registers the job, a missing database or a bad interval registers nothing.
#[cfg_attr(test, mutants::skip)]
pub(super) fn install(collabs: &Collaborators) {
    let settings = collabs.server.key_rotation.settings.clone();
    match register(&settings, collabs.database.is_some()) {
        Registration::Ready => {}
        Registration::Disabled | Registration::MissingDatabase | Registration::Failed(_) => {
            return;
        }
    }
    let Some(store) = collabs.database.as_ref().map(Arc::clone) else {
        return;
    };
    let installed = wiring::spend_runtime(collabs.server.as_ref());
    let (tasks, shutdown) = installed.as_ref().map_or_else(
        || (TaskTracker::new(), CancellationToken::new()),
        |running| (running.tasks.clone(), running.shutdown_signal.clone()),
    );
    let job_tasks = tasks.clone();
    let server = Arc::clone(&collabs.server);
    let job = move || {
        let job_server = Arc::clone(&server);
        let job_store = Arc::clone(&store);
        rotation_once(job_server, job_store, job_tasks.clone())
    };
    if spawn_rotation(job, settings.check_interval_seconds, &tasks, &shutdown).is_none() {
        tracing::warn!("the key rotation job could not be scheduled");
    }
}

// One rotation cycle: the due keys, their regenerations and the hook, over the production store.
#[cfg_attr(test, mutants::skip)]
async fn rotation_once(server: Arc<ServerState>, store: Arc<PostgresStore>, tasks: TaskTracker) {
    let job_settings = server.key_rotation.settings.clone();
    let reset = server.config.sections.budget_reset.clone();
    let database = TimeZoneDatabase::from_env();
    let due = PostgresRotationStore { store: &store };
    let installed = wiring::spend_runtime(&server);
    let lock: Option<&dyn RotationLock> = installed
        .as_ref()
        .map(|running| -> &dyn RotationLock { running.leases.as_ref() });
    let regenerator = ScheduledRegenerator {
        server: Arc::clone(&server),
        store: Arc::clone(&store),
        tasks,
    };
    let hook = RotatedSink;
    let clock = SystemRotationClock;
    let manager = KeyRotationManager {
        due_keys: &due,
        deprecated: &due,
        schedule: &due,
        lock,
        regenerator: &regenerator,
        hook: &hook,
        clock: &clock,
        settings: &job_settings,
        reset: &reset,
        database: &database,
    };
    manager.process_rotations().await;
}

// regenerate_key_fn as _rotate_key calls it, with the internal jobs principal as the caller.
struct ScheduledRegenerator {
    server: Arc<ServerState>,
    store: Arc<PostgresStore>,
    tasks: TaskTracker,
}

#[async_trait]
impl KeyRegenerator for ScheduledRegenerator {
    #[cfg_attr(test, mutants::skip)]
    async fn regenerate(
        &self,
        request: &RegenerateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _caller: &CreateCaller,
        changed_by: &str,
    ) -> Result<Regenerated, CaughtFailure> {
        let auth =
            system_principal(&SystemPrincipal::Jobs).map_err(|error| CaughtFailure::Failure {
                class: "Exception",
                message: error.to_string(),
            })?;
        let principal = jobs_principal();
        let Some(collabs) = wiring::collaborators(&self.server, Some(Arc::clone(&self.store)))
        else {
            return Err(CaughtFailure::Failure {
                class: "Exception",
                message: String::from("the key rotation collaborators could not be built"),
            });
        };
        let mut data = request.clone();
        let response = run::regenerate(
            &collabs,
            run::Call {
                tasks: &self.tasks,
                auth: &auth,
                principal: &principal,
                key: None,
                data: Some(&mut data),
                changed_by: Some(changed_by),
            },
        )
        .await?;
        Ok(Regenerated::Typed(Box::new(response)))
    }
}

// UserAPIKeyAuth.get_litellm_internal_jobs_user_api_key_auth: a service account with the proxy admin role.
#[cfg_attr(test, mutants::skip)]
fn jobs_principal() -> Principal {
    Principal {
        principal_type: PrincipalType::ServiceAccount,
        subject: INTERNAL_JOBS_SERVICE_ACCOUNT.to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: None,
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles: vec![Role::PlatformAdmin],
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key: SourceKey(None),
    }
}
