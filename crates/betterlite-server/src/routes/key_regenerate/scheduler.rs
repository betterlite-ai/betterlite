use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_auth::resolved_key::factories::{SystemPrincipal, system_principal};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_rotation::Settings;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_management::jobs::interval::{
    Registration, ScheduledJob, register, spawn_interval_job,
};
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_regenerate::ports::Regenerated;
use betterlite_server_management::key_rotation::INTERNAL_JOBS_SERVICE_ACCOUNT;
use betterlite_server_management::key_rotation::manager::KeyRotationManager;
use betterlite_server_management::key_rotation::ports::{KeyRegenerator, SystemRotationClock};
use betterlite_server_management::key_rotation::postgres::PostgresRotationStore;
use betterlite_server_management::key_rotation::registration::ROTATION_NAMES;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use super::run;
use super::wiring::{self, Collaborators};
use crate::state::ServerState;

// proxy_server's KEY ROTATION block: true registers the job, a missing database or a bad interval registers nothing.
#[cfg_attr(test, mutants::skip)]
pub(super) fn install(collabs: &Collaborators) {
    let settings = &collabs.server.key_rotation.settings;
    let job = ScheduledJob {
        names: &ROTATION_NAMES,
        enabled: settings.enabled,
        interval_seconds: settings.check_interval_seconds,
        has_database: collabs.database.is_some(),
    };
    match register(&job) {
        Registration::Ready => {}
        Registration::Disabled | Registration::MissingDatabase | Registration::Failed(_) => {
            return;
        }
    }
    let Some(stores) = collabs.database.clone() else {
        return;
    };
    let (tasks, shutdown) = wiring::job_tasks(collabs.server.as_ref());
    let job_tasks = tasks.clone();
    let server = Arc::clone(&collabs.server);
    let tick = move || {
        let job_server = Arc::clone(&server);
        let job_stores = stores.clone();
        let tick_tasks = job_tasks.clone();
        async move {
            rotation_tick(&job_server, &job_stores, tick_tasks)
                .run()
                .await;
        }
    };
    if spawn_interval_job(tick, settings.check_interval_seconds, &tasks, &shutdown).is_none() {
        tracing::warn!("the key rotation job could not be scheduled");
    }
}

// What one rotation cycle reads: the writer store, the shared spend lock and the scheduled regenerator.
pub(super) struct RotationTick<'run> {
    store: &'run PostgresStore,
    pub(super) lock: &'run PodLockManager<RedisLockCache>,
    regenerator: ScheduledRegenerator,
    settings: Settings,
    reset: BudgetResetSettings,
    database: TimeZoneDatabase,
}

// LiteLLM reuses the spend writer's one pod lock manager, so the cycle locks with the server's shared spend lock.
#[cfg_attr(test, mutants::skip)]
pub(super) fn rotation_tick<'run>(
    server: &'run Arc<ServerState>,
    stores: &'run RoutedStores,
    tasks: TaskTracker,
) -> RotationTick<'run> {
    let regenerator = ScheduledRegenerator {
        server: Arc::clone(server),
        stores: stores.clone(),
        tasks,
    };
    RotationTick {
        store: stores.writer.as_ref(),
        lock: server.shared.model_sync.spend_lock.as_ref(),
        regenerator,
        settings: server.key_rotation.settings.clone(),
        reset: server.config.sections.budget_reset.clone(),
        database: TimeZoneDatabase::from_env(),
    }
}

impl RotationTick<'_> {
    // One rotation cycle: the due keys and their regenerations, over the production store.
    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn run(&self) {
        let due = PostgresRotationStore { store: self.store };
        let clock = SystemRotationClock;
        let manager = KeyRotationManager {
            due_keys: &due,
            deprecated: &due,
            schedule: &due,
            lock: Some(self.lock),
            regenerator: &self.regenerator,
            clock: &clock,
            settings: &self.settings,
            reset: &self.reset,
            database: &self.database,
        };
        manager.process_rotations().await;
    }
}

// regenerate_key_fn as _rotate_key calls it, with the internal jobs principal as the caller.
struct ScheduledRegenerator {
    server: Arc<ServerState>,
    stores: RoutedStores,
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
        let collabs = wiring::collaborators(&self.server, Some(self.stores.clone()));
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
