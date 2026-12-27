use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::team::get_team_by_id;
use betterlite_auth::reservation_settlement::backend::SpendCounterBackend;
use betterlite_auth::reservation_settlement::counters::ScopeHold;
use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_auth::spend_increments::{
    SpendIncrementInput, SpendIncrementServices, increment_spend_counters,
};
use betterlite_auth::spend_reseed::production::production_reseed;
use betterlite_auth::spend_reseed::reseed::SpendCounterReseed;
use betterlite_auth::spend_reseed::sql::SqlSpendCounterRows;
use betterlite_auth::spend_writes::SpendCounterWrites;
use betterlite_auth::spend_writes::source::SourceSpendCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_db::window_queue::queue::WindowSpendUpdateQueue;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_server_management::key_info::spend::OwnedDurations;

use crate::spend::callbacks::ports::{SpendCacheUpdates, WorkerCacheUpdates};
use crate::spend::failure::enrich::{FailureIdentityLookup, IdentityLookupError, KeyFacts};
use crate::spend::runtime::SpendRuntime;
use crate::spend::settlement::ports::{CounterBatchScope, SpendCounterIncrement};
use crate::spend_cache_update::cache::SpendCache;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as KeyLookup;
use crate::state::shared::shared_stores;

// Post-call accounting needs the same identities and counters as admission. The registry must not keep its server alive.
pub(super) struct SpendAccounts {
    server: Weak<ServerState>,
    layers: Arc<DualCache<LocalMemoryOps>>,
    sources: Arc<dyn SourceSpendCache>,
    reseed: Arc<SpendCounterReseed<SqlSpendCounterRows>>,
    window: Arc<WindowSpendUpdateQueue>,
}

pub(super) fn accounts(
    state: &Arc<ServerState>,
    db: &PostgresStore,
    runtime: &SpendRuntime,
) -> Arc<SpendAccounts> {
    let zones = runtime.pricing.zone().clone();
    let reseed = production_reseed(
        db.clone(),
        Arc::new(OwnedDurations { zones }),
        runtime.tasks.clone(),
    );
    Arc::new(SpendAccounts {
        server: Arc::downgrade(state),
        layers: Arc::clone(&state.shared.spend_counter_cache),
        sources: Arc::<AuthCache<_>>::clone(&state.shared.auth_cache),
        reseed: Arc::new(reseed),
        window: Arc::clone(&runtime.window),
    })
}

#[async_trait]
impl FailureIdentityLookup for SpendAccounts {
    async fn key_facts(&self, hashed_token: &str) -> Result<KeyFacts, IdentityLookupError> {
        let state = self.server.upgrade().ok_or(KeyLookupError::NoDatabase)?;
        let reader = KeyLookup::install(&state)
            .await
            .ok_or(KeyLookupError::NoDatabase)?;
        let resolved = reader.authenticate(hashed_token).await?;
        let key = SessionRecord::from_auth(&resolved.auth);
        let account = account_limits(&resolved.auth);
        Ok(KeyFacts {
            key_alias: key.key_alias,
            user_id: key.user_id,
            team_id: key.team_id,
            org_id: account.org_id.map(str::to_owned),
            project_id: account.project_id.map(str::to_owned),
        })
    }

    async fn team_alias(&self, team_id: &str) -> Result<Option<String>, IdentityLookupError> {
        let state = self.server.upgrade().ok_or(TeamLookupError::NoDatabase)?;
        let central = state
            .virtual_key_auth
            .central_ports
            .install(
                &state,
                || shared_stores(&state.shared),
                &state.auth_key_lookup.tasks,
            )
            .ok_or(TeamLookupError::NoDatabase)?;
        let team = get_team_by_id(&central.team_lookup, team_id).await?;
        Ok(team.team.fields.base.team_alias)
    }
}

impl CounterBatchScope for SpendCounterScope {
    fn open(&self, counter_keys: &BTreeSet<String>) -> Box<dyn ScopeHold + Send + '_> {
        // Redis batches must stay local to increment below, since the registry shares this outer scope across requests.
        Box::new(self.enter(None, counter_keys))
    }
}

impl SpendCounterIncrement for SpendAccounts {
    async fn increment(&self, input: &SpendIncrementInput<'_>) -> Result<(), SpendIncrementError> {
        let scope = Arc::new(SpendCounterScope::default());
        let writes = SpendCounterWrites {
            layers: Arc::clone(&self.layers),
            sources: Arc::clone(&self.sources),
            reseed: Arc::clone(&self.reseed),
            batch: Arc::<SpendCounterScope>::clone(&scope),
        };
        let tier = self
            .layers
            .redis_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let redis = tier.as_ref();
        let counters = SpendCounterBackend {
            writes: &writes,
            scope: &scope,
            redis,
        };
        let services = SpendIncrementServices {
            writes: &writes,
            scope: &scope,
            redis,
            counters: &counters,
            window_queue: self.window.as_ref(),
        };
        increment_spend_counters(input, &services).await
    }
}

pub(super) fn auth_cache(
    state: &ServerState,
    runtime: &SpendRuntime,
) -> (Arc<dyn SpendCache>, Option<Arc<dyn SpendCacheUpdates>>) {
    let cache: Arc<dyn SpendCache> = Arc::<AuthCache<_>>::clone(&state.shared.auth_cache);
    let updates = state.virtual_key_auth.central_ports.installed_alerts().map(
        |alerts| -> Arc<dyn SpendCacheUpdates> {
            Arc::new(WorkerCacheUpdates {
                cache: Arc::clone(&cache),
                clock: Arc::clone(&alerts.clock),
                alerts,
                tasks: runtime.tasks.clone(),
            })
        },
    );
    (cache, updates)
}

pub(super) struct ServedModels(pub(super) Arc<DeploymentCatalog>);

impl ServedDeployments for ServedModels {
    fn model_info(&self, deployment_id: &str) -> Option<&JsonObject> {
        let index = self.0.id_index.get(deployment_id)?;
        Some(&self.0.models.get(*index)?.model_info)
    }
}
