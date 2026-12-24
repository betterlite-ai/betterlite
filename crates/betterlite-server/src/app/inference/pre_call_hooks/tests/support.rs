use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReadFailure, SpendReader};
use betterlite_auth::auth_pricing::cache::ZeroCostCache;
use betterlite_auth::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError,
};
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, TagBudgetRowsFailure};
use betterlite_auth::auth_tenant_budgets::alerts::{TenantAlert, TenantAlertSink};
use betterlite_auth::current_spend::{CurrentSpendError, SpendQuery};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;

use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::walk::ports::AlertHooks;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::pre_call::key::PreCallKey;
use crate::proxy_logging::state::{CallbackEntry, ProxyLogging};
use crate::proxy_router::router::ProxyRouter;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

pub(super) const BLOCKED_DETAIL: &str = "the test guardrail blocked the request";
const MODEL_LIST: &str = "model_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key}}\n";

// the step's key as the shared pre-call step holds it: a UserAPIKeyAuth with no aliases or router settings
pub(super) struct TestKey {
    pub(super) auth: UserAPIKeyAuth,
}

impl PreCallKey for TestKey {
    fn team_id(&self) -> Option<&str> {
        None
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        None
    }

    fn key_router_settings(&self) -> Option<&JsonValue> {
        None
    }
}

impl Borrow<UserAPIKeyAuth> for TestKey {
    fn borrow(&self) -> &UserAPIKeyAuth {
        &self.auth
    }
}

pub(super) fn key(wire: &str) -> TestKey {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(wire).expect("the key fixture parses");
    TestKey {
        auth: UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture builds"),
    }
}

pub(super) fn data(wire: &str) -> JsonMap {
    serde_json::from_str(wire).expect("the request fixture parses")
}

pub(super) fn server_state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MODEL_LIST)
    .expect("the config loads");
    let executor =
        chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(7)).expect("the executor");
    let state_shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state");
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(state_shared),
    ))
}

// a router over the given model_list entries, each written as the YAML or the database hands it over
pub(super) fn router(entries: &[&str]) -> ProxyRouter {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MODEL_LIST)
    .expect("the config loads");
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    parts.entries = entries
        .iter()
        .map(|entry| serde_json::from_str::<ModelEntry>(entry).expect("the model entry parses"))
        .collect();
    ProxyRouter::build(parts).expect("the router builds")
}

struct NoPipelines;

#[async_trait]
impl PreCallPipelines for NoPipelines {
    async fn execute(&self, _call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }
}

struct UnchangedUnified;

#[async_trait]
impl UnifiedHooks for UnchangedUnified {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
    }
}

struct Unbalanced;

impl GuardrailBalancer for Unbalanced {
    fn should_use_load_balancing(&self, _guardrail_name: &str) -> bool {
        false
    }

    fn available_guardrail(
        &self,
        guardrail_name: &str,
    ) -> Result<Arc<dyn ProxyCallback>, BalanceError> {
        Err(BalanceError::NoCallback {
            guardrail_name: guardrail_name.to_owned(),
        })
    }
}

struct Baseless;

impl GuardrailBases for Baseless {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

struct DroppedSpans;

impl GuardrailSpanSink for DroppedSpans {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

struct EpochClock;

impl InvocationClock for EpochClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct SilentAlerts;

impl AlertHooks for SilentAlerts {
    fn start_hanging_request_check(&self, _data: Option<JsonMap>) {}
}

// installs a PreCallHook into the logging, as the proxy's startup does once the hook parts exist
pub(super) fn install_pre_call(logging: &ProxyLogging) -> Arc<PreCallHook> {
    let execution = Arc::new(HookExecution {
        unified: Arc::new(UnchangedUnified),
        balancer: Arc::new(Unbalanced),
        bases: Arc::new(Baseless),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(DroppedSpans),
        clock: Arc::new(EpochClock),
    });
    let hook = Arc::new(PreCallHook::new(
        Arc::new(NoPipelines),
        execution,
        Arc::new(SilentAlerts),
        None,
        Arc::new(CallbackCache::default()),
    ));
    *logging
        .pre_call
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&hook));
    hook
}

pub(super) fn register(logging: &ProxyLogging, callback: Arc<dyn ProxyCallback>) {
    logging
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .push(CallbackEntry::Built(callback));
}

// a pre_call guardrail that refuses every request it sees
pub(super) struct BlockingGuardrail;

#[async_trait]
impl ProxyCallback for BlockingGuardrail {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        "BlockingGuardrail"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        true
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(self)
    }

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        _data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        Err(ProxyHookError::Http {
            status: 400_u16,
            detail: BLOCKED_DETAIL.to_owned(),
        })
    }
}

impl GuardrailCallback for BlockingGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some("blocking-guardrail")
    }

    fn run_in_parallel(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        true
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        _data: &JsonMap,
        _event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        Ok(true)
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

// a router catalog whose zero-cost cache already settled each model it names
#[derive(Debug, Default)]
pub(super) struct SettledCatalog {
    pub(super) verdicts: ZeroCostCache,
}

impl PricingCatalog for SettledCatalog {
    fn model_group_info(&self, _model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        Ok(None)
    }

    fn model_list(&self, _model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        Ok(Vec::new())
    }

    fn deployment_model_info(
        &self,
        _model_id: &str,
        _model_name: &str,
    ) -> Result<Option<JsonObject>, PricingError> {
        Ok(None)
    }

    fn raw_cost_entry(&self, _model_id: &str) -> Option<&JsonObject> {
        None
    }

    fn zero_cost_cache(&self) -> Option<&ZeroCostCache> {
        Some(&self.verdicts)
    }
}

// the tag rows the database holds: one tag named over with a max budget of 10
pub(super) struct OverBudgetTag {
    row: TagTable,
}

impl Default for OverBudgetTag {
    fn default() -> Self {
        let mut budget: LiteLLMBudgetTable =
            serde_json::from_str("{}").expect("the budget row decodes");
        budget.max_budget = Some(Decimal::TEN);
        let mut row: TagTable =
            serde_json::from_str(r#"{"tag_name":"over","models":[],"spend":0}"#)
                .expect("the tag row decodes");
        row.litellm_budget_table = Some(budget);
        Self { row }
    }
}

#[async_trait]
impl BudgetRows<TagTable> for OverBudgetTag {
    async fn by_names(&self, names: Vec<String>) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        Ok(names
            .iter()
            .filter(|name| **name == self.row.tag_name)
            .map(|_name| self.row.clone())
            .collect())
    }

    async fn registry_rows(&self, _take: i64) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        Ok(vec![self.row.clone()])
    }
}

// the cross-pod spend read: a fixed spend, an unverifiable counter, or a cache failure
pub(super) enum SpendAnswer {
    Spent(Decimal),
    Unverifiable,
    Broken,
}

#[async_trait]
impl SpendReader for SpendAnswer {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        match self {
            Self::Spent(spend) => Ok(*spend),
            Self::Unverifiable => Err(CurrentSpendError::Unverifiable {
                counter_key: query.counter_key.to_owned(),
            }),
            Self::Broken => Err(CurrentSpendError::Cache(SpendReadFailure {
                message: String::from("the spend counter read failed"),
            })),
        }
    }
}

pub(super) struct NoTenantAlerts;

impl TenantAlertSink for NoTenantAlerts {
    fn schedule(&self, _alert: TenantAlert) {}
}
