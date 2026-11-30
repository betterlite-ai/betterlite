#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::budget_admission_handoff::HandoffFlag;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::lock;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Number;

use super::NOOP_NONE;
use super::Settings;
use super::overlay::{
    KeyDefaultBudgetGate, KeyDefaultBudgetSource, apply_key_default_budget, key_default_budget_gate,
};
use super::reservation::{
    RequestState, ReservationError, ReserveInput, reserve_after_common_checks,
};
use super::skip::{SkipError, should_skip_budget_checks};
use super::token_identity;
use crate::agent_policy::AgentResponse;
use crate::auth_cache::gateway_cache;
use crate::auth_cache::payload::PayloadError;
use crate::auth_context_sources::context::ModelContext;
use crate::auth_end_users::defaults::DefaultBudgetLookup;
use crate::auth_end_users::rows::{BudgetFetchError, BudgetRows};
use crate::auth_key_budgets::money::Money;
use crate::auth_pricing::cache::ZeroCostCache;
use crate::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError,
};
use crate::auth_request_models::catalog::{
    Collaborators, ManagedIdDecoders, ManagedIdError, ManagedIdFamily, ModelCatalog,
};
use crate::auth_request_models::sources::DispatchContext;
use crate::budget_counter::{BudgetCounter, CounterEntityType};
use crate::reservation_admission::engine::{Admission, AdmissionRequest};
use crate::reservation_admission::error::AdmissionError;
use crate::reservation_cost::EstimateRequest;
use crate::reservation_cost::error::ReservationCostError;
use crate::reservation_counters::CounterInput;
use crate::reservation_counters::error::ReservationCounterError;
use crate::reservation_request::ReservationServices;
use crate::reservation_request::error::ReservationRequestError;
use crate::reservation_request::ports::{
    ReservationAdmission, ReservationCostSource, ReservationCounterSource, ReservationSettlement,
};
use crate::reservation_settlement::counters::ScopeHold;
use crate::reservation_settlement::entry::{ReservationEntry, counter_to_reservation_entry};
use crate::reservation_settlement::handle::ReservationHandle;
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

fn token(text: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(text).expect("the token decodes");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token constructs")
}

fn row<T>(fields: &str) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_str(fields).expect("the row decodes")
}

fn object(entries: &[(&str, Json)]) -> JsonObject {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn budget(fields: &str) -> LiteLLMBudgetTable {
    row(fields)
}

// the budget row the key's default-budget port reads through the production end-user cache adapter
struct KeyRows;

#[async_trait]
impl BudgetRows for KeyRows {
    async fn find_budget(
        &self,
        _budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, BudgetFetchError> {
        Ok(Some(budget(r#"{"budget_id": "b1", "max_budget": 7}"#)))
    }
}

fn all_five(token: &UserAPIKeyAuth) -> [Option<String>; 5] {
    [
        token
            .view
            .end_user_max_budget
            .map(|value| value.to_string()),
        token.view.end_user_tpm_limit.map(|value| value.to_string()),
        token.view.end_user_rpm_limit.map(|value| value.to_string()),
        token.view.end_user_tpd_limit.map(|value| value.to_string()),
        token
            .view
            .end_user_model_max_budget
            .as_ref()
            .map(|value| format!("{:?}", value.0)),
    ]
}

#[derive(Default)]
struct Budgets {
    calls: Mutex<Vec<String>>,
    budget: Option<LiteLLMBudgetTable>,
}

impl Budgets {
    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl KeyDefaultBudgetSource for Budgets {
    async fn key_default_budget(
        &self,
        key_end_user_budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key_end_user_budget_id.to_owned());
        Ok(self.budget.clone())
    }
}

#[test]
fn noop_slot() {
    let slot: Option<Infallible> = NOOP_NONE;
    assert!(slot.is_none());
}

#[test]
fn key_gate_needs_end_user_and_budget_id() {
    let no_end_user = token(r#"{"token":"sk-1","metadata":{"end_user_budget_id":"b1"}}"#);
    assert_eq!(key_default_budget_gate(&no_end_user), None);
    let no_budget = token(r#"{"token":"sk-1","end_user_id":"eu-1"}"#);
    assert_eq!(key_default_budget_gate(&no_budget), None);
    let gated = token(
        r#"{"token":"sk-1","end_user_id":"eu-1","team_id":"team-1","metadata":{"end_user_budget_id":"b1"}}"#,
    );
    assert_eq!(
        key_default_budget_gate(&gated),
        Some(KeyDefaultBudgetGate {
            budget_id: "b1".to_owned(),
            keep_token_limits: false,
        })
    );
    let identity = token_identity(&gated);
    assert_eq!(identity.end_user_id.as_deref(), Some("eu-1"));
    assert_eq!(identity.team_id.as_deref(), Some("team-1"));
    assert_eq!(token_identity(&no_end_user).team_id, None);
}

#[tokio::test]
async fn present_end_user_null_budget_no_lookup() {
    let mut token = token(r#"{"token":"sk-1","end_user_id":"eu-1"}"#);
    let source = Budgets {
        calls: Mutex::new(Vec::new()),
        budget: Some(budget(r#"{"budget_id": "b1", "max_budget": 5}"#)),
    };
    let end_user: LiteLLMEndUserTable = row(r#"{"user_id": "eu-1", "blocked": false}"#);
    apply_key_default_budget(&mut token, Some(&end_user), "b1", &source, false)
        .await
        .expect("the overlay reads the end-user row");
    assert!(source.calls().is_empty());
    assert_eq!(token.view.end_user_max_budget, None);
}

#[tokio::test]
async fn missing_end_user_resolves_budget() {
    let mut token = token(r#"{"token":"sk-1","end_user_id":"eu-1"}"#);
    let source = Budgets {
        calls: Mutex::new(Vec::new()),
        budget: Some(budget(
            r#"{"budget_id": "b1", "max_budget": 5, "tpm_limit": 7, "rpm_limit": 8, "tpd_limit": 9}"#,
        )),
    };
    apply_key_default_budget(&mut token, None, "b1", &source, false)
        .await
        .expect("the default budget resolves");
    assert_eq!(source.calls(), vec!["b1".to_owned()]);
    assert_eq!(token.view.end_user_max_budget, Some(Decimal::from(5_i32)));
    assert_eq!(token.view.end_user_tpm_limit, Some(7));
    assert_eq!(token.view.end_user_rpm_limit, Some(8));
    assert_eq!(token.view.end_user_tpd_limit, Some(9));
}

#[tokio::test]
async fn key_default_budget_reads_the_key_row() {
    let in_memory =
        Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).expect("the local tier builds"));
    let key_objects =
        Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).expect("the local tier builds"));
    let settings = DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let cache = gateway_cache(in_memory, key_objects, None, settings, 45.0_f64);
    let rows = KeyRows;
    let lookup = DefaultBudgetLookup {
        rows: Some(&rows),
        cache: &cache,
        max_end_user_budget_id: None,
    };
    let found = lookup
        .key_default_budget("b1")
        .await
        .expect("the key's default budget resolves");
    assert_eq!(found.map(|row| row.budget_id), Some(Some("b1".to_owned())));
}

#[tokio::test]
async fn no_budget_keeps_token() {
    let mut token = token(r#"{"token":"sk-1","end_user_id":"eu-1","end_user_max_budget":3}"#);
    let before = all_five(&token);
    let source = Budgets::default();
    apply_key_default_budget(&mut token, None, "b1", &source, true)
        .await
        .expect("an absent budget is not a failure");
    assert_eq!(source.calls(), vec!["b1".to_owned()]);
    assert_eq!(all_five(&token), before);
}

#[tokio::test]
async fn replace_all_five_fields() {
    let mut replaced = token(
        r#"{"token":"sk-1","end_user_id":"eu-1","end_user_max_budget":1,"end_user_tpm_limit":2,"end_user_rpm_limit":3,"end_user_tpd_limit":4,"end_user_model_max_budget":{"gpt":1}}"#,
    );
    let source = Budgets {
        calls: Mutex::new(Vec::new()),
        budget: Some(budget(
            r#"{"max_budget": 11, "tpm_limit": 12, "rpm_limit": 13, "tpd_limit": 14, "model_max_budget": {"gpt": 2}}"#,
        )),
    };
    apply_key_default_budget(&mut replaced, None, "b1", &source, false)
        .await
        .expect("the default budget replaces every field");
    assert_eq!(
        replaced.view.end_user_max_budget,
        Some(Decimal::from(11_i32))
    );
    assert_eq!(replaced.view.end_user_tpm_limit, Some(12));
    assert_eq!(replaced.view.end_user_rpm_limit, Some(13));
    assert_eq!(replaced.view.end_user_tpd_limit, Some(14));
    assert_eq!(
        replaced.view.end_user_model_max_budget,
        Some(Payload(BTreeMap::from([(
            "gpt".to_owned(),
            JsonData::Number(Number::from(2_i32)),
        )])))
    );
    // a budget without a field clears the token's own, since the replacement is wholesale
    let mut cleared = token(r#"{"token":"sk-2","end_user_id":"eu-1","end_user_max_budget":1}"#);
    let empty = Budgets {
        calls: Mutex::new(Vec::new()),
        budget: Some(budget(r#"{"budget_id": "b2"}"#)),
    };
    apply_key_default_budget(&mut cleared, None, "b2", &empty, false)
        .await
        .expect("an empty budget row is applied");
    assert_eq!(cleared.view.end_user_max_budget, None);
}

#[tokio::test]
async fn custom_caps_fill_only_none() {
    let mut token = token(
        r#"{"token":"sk-1","end_user_id":"eu-1","end_user_max_budget":1,"end_user_tpm_limit":2}"#,
    );
    let source = Budgets {
        calls: Mutex::new(Vec::new()),
        budget: Some(budget(
            r#"{"max_budget": 11, "tpm_limit": 12, "rpm_limit": 13, "tpd_limit": 14, "model_max_budget": {"gpt": 2}}"#,
        )),
    };
    apply_key_default_budget(&mut token, None, "b1", &source, true)
        .await
        .expect("the custom caps survive");
    assert_eq!(token.view.end_user_max_budget, Some(Decimal::from(1_i32)));
    assert_eq!(token.view.end_user_tpm_limit, Some(2));
    assert_eq!(token.view.end_user_rpm_limit, Some(13));
    assert_eq!(token.view.end_user_tpd_limit, Some(14));
    assert!(token.view.end_user_model_max_budget.is_some());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Admit,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCounter {
    rows: Vec<&'static str>,
    end_user_id: Option<String>,
    token_max_budget: Option<Decimal>,
    tag_names: Vec<String>,
    apply_user_budget_to_team_keys: bool,
}

fn rows_of(input: &CounterInput<'_>) -> Vec<&'static str> {
    let mut rows = Vec::new();
    if input.team.is_some() {
        rows.push("team");
    }
    if input.user.is_some() {
        rows.push("user");
    }
    if input.end_user.is_some() {
        rows.push("end_user");
    }
    rows
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedAdmission {
    fail_closed: bool,
    reservation_cost: Decimal,
    budget_exceeded_status: u16,
}

#[derive(Default)]
struct Services {
    outcome: Option<Outcome>,
    counters: Mutex<Vec<RecordedCounter>>,
    costs: Mutex<Vec<(String, JsonObject)>>,
    admissions: Mutex<Vec<RecordedAdmission>>,
    releases: Mutex<usize>,
}

impl Services {
    fn new(outcome: Outcome) -> Self {
        Self {
            outcome: Some(outcome),
            counters: Mutex::new(Vec::new()),
            costs: Mutex::new(Vec::new()),
            admissions: Mutex::new(Vec::new()),
            releases: Mutex::new(0),
        }
    }

    fn recorded(&self) -> Vec<RecordedCounter> {
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn admissions(&self) -> Vec<RecordedAdmission> {
        self.admissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn costs(&self) -> Vec<(String, JsonObject)> {
        self.costs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn billable_counter() -> BudgetCounter {
    BudgetCounter {
        counter_key: "spend:key:sk-1".to_owned(),
        max_budget: Decimal::from(100_i32),
        fallback_spend: Decimal::ZERO,
        entity_type: CounterEntityType::Key,
        entity_id: "sk-1".to_owned(),
        source_cache_key: None,
        spend_log_entity_id: None,
        window_duration: None,
        window_start: None,
    }
}

#[async_trait]
impl ReservationCounterSource for Services {
    async fn counters(
        &self,
        input: &CounterInput<'_>,
    ) -> Result<Vec<BudgetCounter>, ReservationCounterError> {
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedCounter {
                rows: rows_of(input),
                end_user_id: input.end_user_id.map(str::to_owned),
                token_max_budget: input.token.view.end_user_max_budget,
                tag_names: input.tag_names.to_vec(),
                apply_user_budget_to_team_keys: input.apply_user_budget_to_team_keys,
            });
        Ok(vec![billable_counter()])
    }
}

#[async_trait]
impl ReservationCostSource for Services {
    async fn input_tokens(
        &self,
        request: &EstimateRequest<'_>,
    ) -> Result<IndexMap<String, usize>, ReservationCostError> {
        self.costs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((request.route.to_owned(), request.body.clone()));
        Ok(IndexMap::from([("input".to_owned(), 3_usize)]))
    }

    async fn max_cost(
        &self,
        _request: &EstimateRequest<'_>,
        _input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        Ok(Some(Decimal::from(10_i32)))
    }

    async fn input_cost(
        &self,
        _request: &EstimateRequest<'_>,
        _input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        Ok(Some(Decimal::from(2_i32)))
    }
}

#[async_trait]
impl ReservationAdmission for Services {
    async fn admit(
        &self,
        request: &AdmissionRequest<'_>,
        applied_entries: &mut Vec<ReservationEntry>,
    ) -> Result<Admission, AdmissionError> {
        self.admissions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedAdmission {
                fail_closed: request.fail_closed_budget_enforcement,
                reservation_cost: request.reservation_cost,
                budget_exceeded_status: request.budget_exceeded_status,
            });
        if self.outcome == Some(Outcome::Denied) {
            return Err(AdmissionError::BudgetExceeded {
                details: Box::new(BudgetExceededDetails {
                    current_cost: Decimal::from(5_i32),
                    max_budget: Decimal::from(4_i32),
                    message: None,
                    provider: String::new(),
                    entity_type: None,
                    entity_id: None,
                    status_code: 429,
                }),
            });
        }
        applied_entries.push(counter_to_reservation_entry(
            &request.counters[0],
            request.reservation_cost,
        ));
        Ok(Admission {
            reserved_cost: request.reservation_cost,
        })
    }
}

struct Held;

impl ScopeHold for Held {}

#[async_trait]
impl ReservationSettlement for Services {
    fn enter_scope(&self, _counter_keys: &BTreeSet<String>) -> Box<dyn ScopeHold + Send + '_> {
        Box::new(Held)
    }

    async fn release_entries(
        &self,
        _entries: &mut [ReservationEntry],
        _default_reserved_cost: Decimal,
    ) {
        let mut releases = self.releases.lock().unwrap_or_else(PoisonError::into_inner);
        *releases = releases.saturating_add(1);
    }
}

fn services_of(services: &Services) -> ReservationServices<'_> {
    ReservationServices {
        counters: services,
        costs: services,
        admission: services,
        settlement: services,
        renewal: None,
        budget_exceeded_status: 422,
        throttle_percentage: None,
    }
}

#[derive(Default)]
struct Stamps(Mutex<Vec<Option<ReservationHandle>>>);

impl Stamps {
    fn recorded(&self) -> Vec<Option<ReservationHandle>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RequestState for Stamps {
    fn stamp_budget_reservation(&self, reservation: Option<&ReservationHandle>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reservation.cloned());
    }
}

#[derive(Debug)]
struct NoDecoders;

impl ManagedIdDecoders for NoDecoders {
    fn decode_family(
        &self,
        _family: ManagedIdFamily,
        _resource_id: &str,
        _catalog: Option<&dyn ModelCatalog>,
        _candidates: &mut Vec<String>,
    ) -> Result<(), ManagedIdError> {
        Ok(())
    }
}

fn request_body(model: Option<&str>) -> JsonObject {
    model.map_or_else(JsonObject::new, |name| {
        object(&[("model", Json::Text(name.to_owned()))])
    })
}

// a reservation that reaches the admission: one counter, a positive estimate and one applied entry
async fn reservation_case(
    token: &mut UserAPIKeyAuth,
    services: &Services,
    settings: Settings,
    skip: bool,
    request: Option<&dyn RequestState>,
) -> Result<Option<ReservationHandle>, ReservationError> {
    let body = request_body(Some("gpt-test"));
    let input = ReserveInput {
        token,
        body: &body,
        route: "/v1/chat/completions",
        catalog: None,
        decoders: &NoDecoders,
        team: None,
        user: None,
        end_user_id: None,
        end_user: None,
        tag_names: &[],
        settings,
        skip_budget_checks: skip,
        request,
    };
    reserve_after_common_checks(input, Some(&services_of(services))).await
}

#[tokio::test]
async fn reservation_clears_old_state() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    token.extra.budget_reservation = Some(Payload::default());
    let services = Services::new(Outcome::Admit);
    let settings = Settings {
        disable_budget_reservation: HandoffFlag(true),
        apply_user_budget_to_team_keys: HandoffFlag(false),
        fail_closed_budget_enforcement: HandoffFlag(false),
    };
    let reservation = reservation_case(&mut token, &services, settings, false, None)
        .await
        .expect("a disabled reservation is not a failure");
    assert!(reservation.is_none());
    assert_eq!(token.extra.budget_reservation, None);
    assert!(services.recorded().is_empty());
}

#[tokio::test]
async fn reservation_disabled() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let services = Services::new(Outcome::Admit);
    let stamps = Stamps::default();
    let settings = Settings {
        disable_budget_reservation: HandoffFlag(true),
        apply_user_budget_to_team_keys: HandoffFlag(false),
        fail_closed_budget_enforcement: HandoffFlag(false),
    };
    let reservation = reservation_case(&mut token, &services, settings, false, Some(&stamps))
        .await
        .expect("a disabled reservation is not a failure");
    assert!(reservation.is_none());
    assert!(services.recorded().is_empty());
    assert!(services.costs().is_empty());
    assert_eq!(stamps.recorded().len(), 1);
    assert!(stamps.recorded()[0].is_none());
}

#[tokio::test]
async fn reservation_without_services() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    token.extra.budget_reservation = Some(Payload::default());
    let body = request_body(Some("gpt-test"));
    let stamps = Stamps::default();
    let input = ReserveInput {
        token: &mut token,
        body: &body,
        route: "/v1/chat/completions",
        catalog: None,
        decoders: &NoDecoders,
        team: None,
        user: None,
        end_user_id: None,
        end_user: None,
        tag_names: &[],
        settings: Settings::default(),
        skip_budget_checks: false,
        request: Some(&stamps),
    };
    let reservation = reserve_after_common_checks(input, None)
        .await
        .expect("no services is not a failure");
    assert!(reservation.is_none());
    assert_eq!(token.extra.budget_reservation, None);
    assert_eq!(stamps.recorded().len(), 1);
    assert!(stamps.recorded()[0].is_none());
}

#[tokio::test]
async fn skip_no_raw_body_read() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let services = Services::new(Outcome::Admit);
    let stamps = Stamps::default();
    let reservation = reservation_case(
        &mut token,
        &services,
        Settings::default(),
        true,
        Some(&stamps),
    )
    .await
    .expect("a skipped reservation is not a failure");
    // the skipped branch never reaches reserve_budget_for_request, so nothing reads the request body
    assert!(reservation.is_none());
    assert!(services.recorded().is_empty());
    assert!(services.costs().is_empty());
    assert!(services.admissions().is_empty());
    assert_eq!(stamps.recorded().len(), 1);
    assert!(stamps.recorded()[0].is_none());
}

#[rstest]
#[case::off(false, false)]
#[case::on(true, true)]
#[tokio::test]
async fn strict_boolean_reservation_flags(#[case] apply: bool, #[case] fail_closed: bool) {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let services = Services::new(Outcome::Admit);
    let settings = Settings {
        disable_budget_reservation: HandoffFlag(false),
        apply_user_budget_to_team_keys: HandoffFlag(apply),
        fail_closed_budget_enforcement: HandoffFlag(fail_closed),
    };
    let reservation = reservation_case(&mut token, &services, settings, false, None)
        .await
        .expect("the reservation runs");
    assert!(reservation.is_some());
    assert_eq!(services.recorded()[0].apply_user_budget_to_team_keys, apply);
    assert_eq!(services.admissions()[0].fail_closed, fail_closed);
}

#[tokio::test]
async fn billing_policy_forces_fail_closed() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let policy: AgentResponse = serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"managed-agent","agent_card_params":{}}"#,
    )
    .expect("the agent policy decodes");
    token.extra.billing_agent_policy = Some(policy);
    let services = Services::new(Outcome::Admit);
    let reservation = reservation_case(&mut token, &services, Settings::default(), false, None)
        .await
        .expect("the reservation runs");
    assert!(reservation.is_some());
    assert!(services.admissions()[0].fail_closed);
}

#[tokio::test]
async fn reserve_passes_raw_and_typed_context() {
    let mut token = token(r#"{"token":"sk-1","end_user_id":"eu-1"}"#);
    let services = Services::new(Outcome::Admit);
    let team: LiteLLMTeamTable = row(r#"{"team_id": "team-1"}"#);
    let user: LiteLLMUserTable = row(r#"{"user_id": "user-1"}"#);
    let end_user: LiteLLMEndUserTable = row(r#"{"user_id": "eu-1", "blocked": false}"#);
    let body = request_body(Some("gpt-test"));
    let tags = vec!["team-a".to_owned()];
    let settings = Settings {
        disable_budget_reservation: HandoffFlag(false),
        apply_user_budget_to_team_keys: HandoffFlag(true),
        fail_closed_budget_enforcement: HandoffFlag(false),
    };
    let input = ReserveInput {
        token: &mut token,
        body: &body,
        route: "/v1/chat/completions",
        catalog: None,
        decoders: &NoDecoders,
        team: Some(&team),
        user: Some(&user),
        end_user_id: Some("eu-1"),
        end_user: Some(&end_user),
        tag_names: &tags,
        settings,
        skip_budget_checks: false,
        request: None,
    };
    let reservation = reserve_after_common_checks(input, Some(&services_of(&services)))
        .await
        .expect("the reservation is made");
    assert_reserved_context(reservation, &services, &body, &tags);
}

fn assert_reserved_context(
    reservation: Option<ReservationHandle>,
    services: &Services,
    body: &JsonObject,
    tags: &[String],
) {
    assert_eq!(
        lock(&reservation.unwrap().0).reserved_cost,
        Decimal::from(10_i32)
    );
    let counters = services.recorded();
    let recorded = &counters[0];
    assert_eq!(recorded.rows, vec!["team", "user", "end_user"]);
    assert_eq!(recorded.end_user_id.as_deref(), Some("eu-1"));
    assert_eq!(recorded.tag_names, tags);
    assert!(recorded.apply_user_budget_to_team_keys);
    let estimates = services.costs();
    let (route, recorded_body) = &estimates[0];
    assert_eq!(route, "/v1/chat/completions");
    assert_eq!(recorded_body, body);
    assert_eq!(
        services.admissions()[0].reservation_cost,
        Decimal::from(10_i32)
    );
    assert_eq!(services.admissions()[0].budget_exceeded_status, 422);
}

#[tokio::test]
async fn request_none() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let services = Services::new(Outcome::Admit);
    let reservation = reservation_case(&mut token, &services, Settings::default(), false, None)
        .await
        .expect("a request-less reservation is made");
    assert!(reservation.is_some());
    assert!(token.extra.budget_reservation.is_some());
}

#[tokio::test]
async fn request_state_after_success() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let services = Services::new(Outcome::Admit);
    let stamps = Stamps::default();
    let reservation = reservation_case(
        &mut token,
        &services,
        Settings::default(),
        false,
        Some(&stamps),
    )
    .await
    .expect("the reservation is made");
    let handle = reservation.expect("a reservation exists");
    assert_eq!(lock(&handle.0).reserved_cost, Decimal::from(10_i32));
    let recorded_stamps = stamps.recorded();
    assert_eq!(recorded_stamps.len(), 1);
    let stamped = recorded_stamps[0]
        .as_ref()
        .expect("the reservation is stamped");
    assert_eq!(lock(&stamped.0).reserved_cost, Decimal::from(10_i32));
}

// the JSON payload request.state.budget_reservation keeps for the spend logs
#[tokio::test]
async fn token_payload_records_the_reservation() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let services = Services::new(Outcome::Admit);
    let reservation = reservation_case(&mut token, &services, Settings::default(), false, None)
        .await
        .expect("the reservation is made");
    assert!(reservation.is_some());
    let payload = token
        .extra
        .budget_reservation
        .as_ref()
        .expect("the token records the reservation");
    assert_eq!(
        payload.0.get("reserved_cost"),
        Some(&JsonData::Number(Number::from(10_i32)))
    );
    assert_eq!(payload.0.get("finalized"), Some(&JsonData::Bool(false)));
    let entry = JsonData::Object(BTreeMap::from([
        (
            "applied_adjustment".to_owned(),
            JsonData::Number(Number::from(0_i32)),
        ),
        (
            "counter_key".to_owned(),
            JsonData::String("spend:key:sk-1".to_owned()),
        ),
        ("entity_id".to_owned(), JsonData::String("sk-1".to_owned())),
        ("entity_type".to_owned(), JsonData::String("key".to_owned())),
        (
            "reserved_cost".to_owned(),
            JsonData::Number(Number::from(10_i32)),
        ),
    ]));
    assert_eq!(
        payload.0.get("entries"),
        Some(&JsonData::Array(vec![entry]))
    );
}

#[tokio::test]
async fn reservation_error_no_state_write() {
    let mut token = token(r#"{"token":"sk-1"}"#);
    let services = Services::new(Outcome::Denied);
    let stamps = Stamps::default();
    let outcome = reservation_case(
        &mut token,
        &services,
        Settings::default(),
        false,
        Some(&stamps),
    )
    .await;
    assert!(matches!(
        outcome,
        Err(ReservationError::Request(
            ReservationRequestError::Admission(AdmissionError::BudgetExceeded { .. })
        ))
    ));
    assert_eq!(token.extra.budget_reservation, None);
    assert!(stamps.recorded().is_empty());
}

#[derive(Debug, Default)]
struct Pricing {
    groups: BTreeMap<String, ModelGroupCosts>,
    lists: BTreeMap<String, Vec<PricingDeployment>>,
    costs: BTreeMap<String, JsonObject>,
}

impl PricingCatalog for Pricing {
    fn model_group_info(&self, model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        Ok(self.groups.get(model).copied())
    }

    fn model_list(&self, model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        Ok(self.lists.get(model).cloned().unwrap_or_default())
    }

    fn deployment_model_info(
        &self,
        _model_id: &str,
        _model_name: &str,
    ) -> Result<Option<JsonObject>, PricingError> {
        Ok(None)
    }

    fn raw_cost_entry(&self, model_id: &str) -> Option<&JsonObject> {
        self.costs.get(model_id)
    }

    fn zero_cost_cache(&self) -> Option<&ZeroCostCache> {
        None
    }
}

fn free_pricing() -> Pricing {
    let mut pricing = Pricing::default();
    let zero = Some(Money::Finite(Decimal::ZERO));
    pricing.groups.insert(
        "free-model".to_owned(),
        ModelGroupCosts {
            input_cost_per_token: zero,
            output_cost_per_token: zero,
        },
    );
    pricing.lists.insert(
        "free-model".to_owned(),
        vec![PricingDeployment {
            litellm_params: JsonObject::new(),
            model_info: object(&[("id", Json::Text("free-id".to_owned()))]),
        }],
    );
    pricing.costs.insert(
        "free-id".to_owned(),
        object(&[
            ("input_cost_per_token", Json::Number(Number::from(0_i32))),
            ("output_cost_per_token", Json::Number(Number::from(0_i32))),
        ]),
    );
    pricing.groups.insert(
        "paid-model".to_owned(),
        ModelGroupCosts {
            input_cost_per_token: Some(Money::Finite(Decimal::ONE)),
            output_cost_per_token: Some(Money::Finite(Decimal::ONE)),
        },
    );
    pricing
}

fn skip_outcome(body: &JsonObject, router: Option<&dyn PricingCatalog>) -> Result<bool, SkipError> {
    let path_params = BTreeSet::new();
    let context = ModelContext {
        route: "/v1/chat/completions",
        body,
        headers: None,
        query: None,
        dispatch: DispatchContext {
            endpoint_marker: None,
            path_params: &path_params,
        },
        team_id: None,
    };
    let collaborators = Collaborators {
        catalog: None,
        decoders: &NoDecoders,
    };
    should_skip_budget_checks(&context, &collaborators, router)
}

#[test]
fn missing_model_or_router_not_free() {
    let pricing = free_pricing();
    let priced = skip_outcome(&request_body(Some("free-model")), Some(&pricing)).unwrap();
    assert!(priced);
    let no_model = skip_outcome(&request_body(None), Some(&pricing)).unwrap();
    assert!(!no_model);
    let no_router = skip_outcome(&request_body(Some("free-model")), None).unwrap();
    assert!(!no_router);
}

#[test]
fn zero_cost_skip() {
    let pricing = free_pricing();
    assert!(skip_outcome(&request_body(Some("free-model")), Some(&pricing)).unwrap());
    assert!(!skip_outcome(&request_body(Some("paid-model")), Some(&pricing)).unwrap());
    assert!(!skip_outcome(&request_body(Some("unpriced-model")), Some(&pricing)).unwrap());
    assert!(!skip_outcome(&request_body(Some("missing-model")), Some(&pricing)).unwrap());
}
