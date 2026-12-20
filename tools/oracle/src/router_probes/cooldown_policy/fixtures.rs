use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_decisions::policy::{
    AllowedFailsPolicy, CooldownPolicy, FailureThresholds,
};
use betterlite_router::cooldown_policy::counter::AllowedFailsStore;
use betterlite_router::cooldown_policy::direct::SetCooldownFuture;
use betterlite_router::cooldown_policy::event::{
    CooldownEvent, CooldownObservationError, CooldownObserver,
};
use betterlite_router::cooldown_policy::service::{CooldownPolicyService, CooldownSource};
use betterlite_router::cooldown_state::cooldown::CooldownCache;
use betterlite_router::cooldown_state::record::CooldownRecord;
use betterlite_router::cooldown_state::settings::Settings as CooldownSettings;
use betterlite_router::cooldown_state::shared::{CooldownWriteFuture, SharedCooldowns};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::routing_read_batch::store::{BatchRead, BatchReadFuture};
use betterlite_router::routing_state::Settings as CounterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{Clock, RouteKey, RoutingValueStore, StoreSettings};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::Number;

use super::EventOutput;

pub(crate) struct RouterSpec {
    pub(crate) allowed_fails: u32,
    pub(crate) default_allowed_fails: u32,
    pub(crate) cooldown_time: Seconds,
    pub(crate) disable_cooldowns: bool,
    pub(crate) allowed_fails_policy: Option<AllowedFailsPolicy>,
}

pub(crate) struct DeploymentDescription {
    pub(crate) id: String,
    pub(crate) model_name: String,
    pub(crate) model: String,
    pub(crate) api_base: Option<String>,
    pub(crate) provider_default: bool,
    pub(crate) allowed_fails: Option<u32>,
    pub(crate) params_cooldown_time: Option<Seconds>,
    pub(crate) info_cooldown_time: Option<Seconds>,
    pub(crate) team_id: Option<String>,
    pub(crate) team_public_model_name: Option<String>,
}

pub(crate) fn clock_at(unix_millis: i64) -> Result<Clock, String> {
    let seconds = Decimal::from(unix_millis)
        .checked_div(Decimal::from(1_000_i64))
        .and_then(|value| value.to_f64())
        .ok_or_else(|| format!("{unix_millis} milliseconds cannot be represented as seconds"))?;
    let clock = Arc::new(Mutex::new(seconds));
    let handle = Arc::clone(&clock);
    Ok(Arc::new(move || {
        *handle.lock().unwrap_or_else(PoisonError::into_inner)
    }))
}

fn spec(input: &DeploymentDescription) -> Result<DeploymentSpec, String> {
    DeploymentSpec::new(
        input.model_name.clone(),
        params(input)?,
        model_info(input)?,
        JsonObject::new(),
        || "generated".to_owned(),
    )
    .map_err(|error| error.to_string())
}

fn params(input: &DeploymentDescription) -> Result<JsonObject, String> {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(input.model.clone()));
    params.insert("api_key".to_owned(), Json::Text("sk-probe".to_owned()));
    if let Some(api_base) = &input.api_base {
        params.insert("api_base".to_owned(), Json::Text(api_base.clone()));
    }
    insert_cooldown_time(&mut params, input.params_cooldown_time)?;
    Ok(params)
}

fn model_info(input: &DeploymentDescription) -> Result<JsonObject, String> {
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text(input.id.clone()));
    if let Some(allowed_fails) = input.allowed_fails {
        info.insert(
            "allowed_fails".to_owned(),
            Json::Number(Number::from(allowed_fails)),
        );
    }
    insert_cooldown_time(&mut info, input.info_cooldown_time)?;
    if let Some(team_id) = &input.team_id {
        info.insert("team_id".to_owned(), Json::Text(team_id.clone()));
    }
    if let Some(public_name) = &input.team_public_model_name {
        info.insert(
            "team_public_model_name".to_owned(),
            Json::Text(public_name.clone()),
        );
    }
    Ok(info)
}

fn insert_cooldown_time(
    object: &mut JsonObject,
    cooldown_time: Option<Seconds>,
) -> Result<(), String> {
    let Some(configured) = cooldown_time else {
        return Ok(());
    };
    let seconds = configured.0;
    let number = Number::from_f64(seconds)
        .ok_or_else(|| format!("{seconds} cannot be represented as a JSON number"))?;
    object.insert("cooldown_time".to_owned(), Json::Number(number));
    Ok(())
}

fn build_catalog(deployments: &[DeploymentDescription]) -> Result<DeploymentCatalog, String> {
    let mut catalog = DeploymentCatalog::default();
    for deployment in deployments {
        catalog.push(spec(deployment)?);
        if deployment.provider_default {
            catalog.provider_default_ids.push(deployment.id.clone());
        }
    }
    Ok(catalog)
}

const fn store_settings() -> StoreSettings {
    StoreSettings {
        max_size_in_memory: None,
        default_ttl_seconds: None,
        max_size_per_item: None,
        loaded_max_size_per_item_kib: 1024,
    }
}

const fn counter_settings() -> CounterSettings {
    CounterSettings {
        sync_interval: None,
        default_sync_interval: Duration::from_secs(60),
        should_batch_redis_writes: false,
    }
}

fn cooldown_policy(router: &RouterSpec) -> CooldownPolicy {
    CooldownPolicy {
        allowed_fails: router.allowed_fails,
        default_allowed_fails: router.default_allowed_fails,
        cooldown_time: router.cooldown_time,
        disable_cooldowns: router.disable_cooldowns,
        allowed_fails_policy: router.allowed_fails_policy.clone(),
        thresholds: FailureThresholds::default(),
    }
}

// router_cooldown_event_callback's five values, recorded from the one typed observer hook
#[derive(Default)]
pub(super) struct Recorder {
    events: Mutex<Vec<EventOutput>>,
}

impl Recorder {
    pub(super) fn events(&self) -> Vec<EventOutput> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl CooldownObserver for Recorder {
    fn deployment_cooled_down(
        &self,
        event: &CooldownEvent<'_>,
    ) -> Result<(), CooldownObservationError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(EventOutput {
                model_name: event.model_name.to_owned(),
                model_id: event.model_id.to_owned(),
                api_base: event.api_base.to_owned(),
                provider: event.provider.to_owned(),
                exception_status: event.exception_status.to_owned(),
            });
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeCooldowns {
    records: Mutex<BTreeMap<RouteKey, CooldownRecord>>,
}

impl SharedCooldowns for FakeCooldowns {
    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, CooldownRecord> {
        Box::pin(async move {
            let records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
            let values = keys.iter().map(|key| records.get(key).cloned()).collect();
            BatchRead {
                values,
                warning: None,
            }
        })
    }

    fn write<'store>(
        &'store self,
        key: &'store RouteKey,
        record: &'store CooldownRecord,
        _ttl_seconds: f64,
    ) -> CooldownWriteFuture<'store> {
        Box::pin(async move {
            self.records
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key.clone(), record.clone());
        })
    }
}

pub(crate) struct ProbeFixture {
    pub(crate) service: CooldownPolicyService<RoutingStateStore>,
    pub(crate) counters: Arc<RouterCounters<RoutingStateStore>>,
    pub(super) recorder: Arc<Recorder>,
    catalog: DeploymentCatalog,
    aliases: AliasMap,
    groups: RoutingGroupIndex,
}

impl ProbeFixture {
    pub(crate) fn build(
        router: &RouterSpec,
        deployments: &[DeploymentDescription],
        clock: &Clock,
    ) -> Result<Self, String> {
        let store = Arc::new(
            RoutingValueStore::new(store_settings(), Arc::clone(clock))
                .map_err(|error| error.to_string())?,
        );
        let counters = Arc::new(RouterCounters::new(
            counter_settings(),
            Arc::clone(&store),
            None,
        ));
        let shared: Arc<dyn SharedCooldowns> = Arc::new(FakeCooldowns::default());
        let cooldowns = CooldownCache::new(&CooldownSettings::default(), shared, Arc::clone(clock));
        let recorder = Arc::new(Recorder::default());
        let observer: Arc<dyn CooldownObserver> = Arc::<Recorder>::clone(&recorder);
        let catalog = build_catalog(deployments)?;
        let service = CooldownPolicyService::new(
            cooldown_policy(router),
            cooldowns,
            Arc::clone(&counters),
            AllowedFailsStore {
                local: store,
                remote: None,
            },
            vec![observer],
        );
        Ok(Self {
            service,
            counters,
            recorder,
            catalog,
            aliases: AliasMap::new(),
            groups: RoutingGroupIndex::default(),
        })
    }

    // the lookup's dyn Fn provider is not Sync, so it stays inside this sync call; boxing the service future keeps the probe futures shallow
    pub(crate) fn cooling(&self, source: CooldownSource<'_>) -> SetCooldownFuture<'_> {
        let no_provider = |_model: &str| -> Option<String> { None };
        let lookup = CatalogLookup {
            catalog: &self.catalog,
            model_group_alias: &self.aliases,
            routing_groups: &self.groups,
            inferred_provider: &no_provider,
        };
        Box::pin(self.service.cool_deployment(&lookup, source))
    }
}
