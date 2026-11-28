#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use rust_decimal::Decimal;
use tracing::field::{Field, Visit};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;

use crate::auth_key_budgets::money::Money;
use crate::auth_key_budgets::spend::{SpendReadError, SpendReadFailure, SpendReader};
use crate::auth_pricing::cache::ZeroCostCache;
use crate::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError,
};
use crate::current_spend::{CurrentSpendError, SpendQuery};
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use super::{
    FallbackBudgetSettings as _, ROUTER_FALLBACK_BUDGET_CHECK, RouterFallbackBudgetCheck,
    enforced_by_general_settings,
};

const FREE: &str = "free-model";
const PAID: &str = "paid-model";
const SPEND_FAILURE: &str = "spend counter unavailable";

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn free_cost() -> Option<Money> {
    Some(Money::Finite(Decimal::ZERO))
}

fn object(entries: Vec<(&str, Json)>) -> JsonObject {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

#[derive(Debug, Default)]
struct FakeCatalog {
    groups: BTreeMap<String, ModelGroupCosts>,
    deployments: BTreeMap<String, Vec<PricingDeployment>>,
    costs: BTreeMap<String, JsonObject>,
}

impl PricingCatalog for FakeCatalog {
    fn model_group_info(&self, model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        Ok(self.groups.get(model).copied())
    }

    fn model_list(&self, model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        Ok(self.deployments.get(model).cloned().unwrap_or_default())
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

// the free group is explicitly configured at zero and the paid group has no group info, so it is assumed to have cost
fn catalog() -> FakeCatalog {
    let mut catalog = FakeCatalog::default();
    catalog.groups.insert(
        FREE.to_owned(),
        ModelGroupCosts {
            input_cost_per_token: free_cost(),
            output_cost_per_token: free_cost(),
        },
    );
    catalog.deployments.insert(
        FREE.to_owned(),
        vec![PricingDeployment {
            litellm_params: JsonObject::new(),
            model_info: object(vec![("id", Json::Text("free-model-id".to_owned()))]),
        }],
    );
    catalog.costs.insert(
        "free-model-id".to_owned(),
        object(vec![("input_cost_per_token", Json::Null)]),
    );
    catalog
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Recorded,
    StaleLow,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
struct RecordedQuery {
    counter_key: String,
    fallback_spend: Decimal,
    max_budget: Option<Decimal>,
    fallback_authoritative: bool,
    windowed: bool,
}

fn snapshot(query: &SpendQuery<'_>) -> RecordedQuery {
    RecordedQuery {
        counter_key: query.counter_key.to_owned(),
        fallback_spend: query.fallback_spend,
        max_budget: query.max_budget,
        fallback_authoritative: query.fallback_authoritative,
        windowed: query.window.entity_type.is_some()
            || query.window.entity_id.is_some()
            || query.window.duration.is_some()
            || query.window.start.is_some(),
    }
}

struct ScriptedReader {
    answers: Mutex<Vec<Answer>>,
    queries: Mutex<Vec<RecordedQuery>>,
}

impl ScriptedReader {
    fn new(answers: Vec<Answer>) -> Self {
        Self {
            answers: Mutex::new(answers),
            queries: Mutex::new(Vec::new()),
        }
    }

    fn queries(&self) -> Vec<RecordedQuery> {
        self.queries.lock().unwrap().clone()
    }
}

#[async_trait]
impl SpendReader for ScriptedReader {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        self.queries.lock().unwrap().push(snapshot(query));
        let answer = {
            let mut answers = self.answers.lock().unwrap();
            assert!(
                !answers.is_empty(),
                "the reader ran out of scripted answers"
            );
            answers.remove(0)
        };
        match answer {
            Answer::Recorded => Ok(query.fallback_spend),
            Answer::StaleLow => Ok(if query.max_budget.is_some() {
                query.fallback_spend
            } else {
                Decimal::ZERO
            }),
            Answer::Unavailable => Err(CurrentSpendError::Cache(SpendReadFailure {
                message: SPEND_FAILURE.to_owned(),
            })),
        }
    }
}

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Warnings {
    fn messages(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: Subscriber> Layer<S> for Warnings {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        if *event.metadata().level() != Level::WARN {
            return;
        }
        let mut message = Message::default();
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }
}

fn warnings() -> (DefaultGuard, Warnings) {
    let capture = Warnings::default();
    let guard = set_default(registry().with(capture.clone()));
    (guard, capture)
}

struct Rig {
    settings: SettingsStore,
    reader: ScriptedReader,
    catalog: FakeCatalog,
}

impl Rig {
    fn new(answers: Vec<Answer>) -> Self {
        Self {
            settings: SettingsStore::from(Section::GeneralSettings),
            reader: ScriptedReader::new(answers),
            catalog: catalog(),
        }
    }

    fn with_settings(mut self, pairs: &[(&str, JsonValue)]) -> Self {
        self.settings.apply_runtime_values(runtime(pairs));
        self
    }

    fn check(&self) -> RouterFallbackBudgetCheck<'_> {
        RouterFallbackBudgetCheck {
            is_enforced: enforced_by_general_settings,
            settings: &self.settings,
            spend: &self.reader,
            catalog: Some(&self.catalog),
        }
    }

    async fn call(&self, model: &str, request: &BTreeMap<String, JsonData>) -> bool {
        self.check().call(model, request).await
    }

    async fn within_budget(&self, model: &str, token: &UserAPIKeyAuth) -> bool {
        self.check()
            .within_budget_for_model(model, token)
            .await
            .unwrap()
    }
}

fn runtime(pairs: &[(&str, JsonValue)]) -> BTreeMap<String, JsonValue> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn token(fields: &str) -> UserAPIKeyAuth {
    let JsonData::Object(map) = serde_json::from_str(fields).unwrap() else {
        panic!("the token fields must be an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).unwrap()
}

fn metadata(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

fn request_of(pairs: &[(&str, &str)]) -> BTreeMap<String, JsonData> {
    pairs
        .iter()
        .map(|(field, text)| ((*field).to_owned(), metadata(text)))
        .collect()
}

fn with_key(fields: &str) -> BTreeMap<String, JsonData> {
    request_of(&[("metadata", &format!("{{\"user_api_key_auth\": {fields}}}"))])
}

fn read(counter_key: &str, fallback_spend: &str, max_budget: Option<&str>) -> RecordedQuery {
    RecordedQuery {
        counter_key: counter_key.to_owned(),
        fallback_spend: dec(fallback_spend),
        max_budget: max_budget.map(dec),
        fallback_authoritative: false,
        windowed: false,
    }
}

fn parsed(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

#[rstest]
#[case::absent(vec![])]
#[case::null(vec![("enforce_fallback_budget", JsonValue::Null)])]
#[case::true_value(vec![("enforce_fallback_budget", JsonValue::Bool(true))])]
#[case::unrelated(vec![("apply_user_budget_to_team_keys", JsonValue::Bool(true))])]
fn settings_view_defaults_to_enforced(#[case] pairs: Vec<(&str, JsonValue)>) {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.apply_runtime_values(runtime(&pairs));
    assert!(enforced_by_general_settings(&store));
}

#[test]
fn settings_view_reads_every_call() {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.apply_runtime_values(BTreeMap::new());
    assert!(enforced_by_general_settings(&store));
    store.apply_runtime_values(runtime(&[(
        "enforce_fallback_budget",
        JsonValue::Bool(false),
    )]));
    assert!(!enforced_by_general_settings(&store));
}

#[rstest]
#[case::text(parsed("\"false\""))]
#[case::number(parsed("0"))]
#[case::list(parsed("[]"))]
#[case::object(parsed("{}"))]
fn settings_view_keeps_enforcement_on_for_other_types(#[case] value: JsonValue) {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.apply_runtime_values(runtime(&[("enforce_fallback_budget", value)]));
    let (_guard, logs) = warnings();
    assert!(enforced_by_general_settings(&store));
    assert_eq!(
        logs.messages(),
        vec![
            "general_settings.enforce_fallback_budget is not a boolean; fallback budget enforcement stays on"
                .to_owned()
        ]
    );
}

#[tokio::test]
async fn zero_cost_target_is_allowed_when_over_budget() {
    let rig = Rig::new(Vec::new());
    let request = with_key(
        r#"{"token": "hashed", "spend": 1900.0, "max_budget": 50.0, "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(rig.call(FREE, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn zero_cost_target_skips_both_budget_reads() {
    let rig = Rig::new(Vec::new());
    let over = token(
        r#"{"token": "hashed", "spend": 1900.0, "max_budget": 50.0, "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(rig.within_budget(FREE, &over).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn paid_target_is_denied_over_key_budget() {
    let rig = Rig::new(vec![Answer::Recorded]);
    let request =
        with_key(r#"{"token": "hashed", "spend": 100.0, "max_budget": 50.0, "user_id": "u1"}"#);
    assert!(!rig.call(PAID, &request).await);
    assert_eq!(
        rig.reader.queries(),
        vec![read("spend:key:hashed", "100", Some("50"))]
    );
}

#[tokio::test]
async fn paid_target_is_allowed_below_key_budget() {
    let rig = Rig::new(vec![Answer::Recorded]);
    let request = with_key(r#"{"token": "hashed", "spend": 49.99, "max_budget": 50.0}"#);
    assert!(rig.call(PAID, &request).await);
    assert_eq!(
        rig.reader.queries(),
        vec![read("spend:key:hashed", "49.99", Some("50"))]
    );
}

#[tokio::test]
async fn paid_target_is_denied_at_exact_key_budget() {
    let rig = Rig::new(vec![Answer::Recorded]);
    let request = with_key(r#"{"token": "hashed", "spend": 50.0, "max_budget": 50.0}"#);
    assert!(!rig.call(PAID, &request).await);
}

#[tokio::test]
async fn paid_target_is_denied_over_user_budget() {
    let rig = Rig::new(vec![Answer::Recorded]);
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(!rig.call(PAID, &request).await);
    assert_eq!(
        rig.reader.queries(),
        vec![read("spend:user:u1", "1900", Some("50"))]
    );
}

#[tokio::test]
async fn paid_target_is_denied_at_exact_user_budget() {
    let rig = Rig::new(vec![Answer::Recorded]);
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "user_id": "u1", "user_spend": 50.0, "user_max_budget": 50.0}"#,
    );
    assert!(!rig.call(PAID, &request).await);
}

#[tokio::test]
async fn paid_target_without_budgets_is_allowed() {
    let rig = Rig::new(Vec::new());
    let request =
        with_key(r#"{"token": "hashed", "spend": 9999.0, "user_id": "u1", "user_spend": 9999.0}"#);
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn user_budget_without_user_id_is_skipped() {
    let rig = Rig::new(Vec::new());
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn key_budget_without_token_is_skipped() {
    let rig = Rig::new(Vec::new());
    let request = with_key(r#"{"spend": 1900.0, "max_budget": 50.0}"#);
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn team_key_ignores_personal_budget_by_default() {
    let rig = Rig::new(Vec::new());
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "team_id": "t1", "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn team_key_follows_personal_budget_when_opted_in() {
    let rig = Rig::new(vec![Answer::Recorded])
        .with_settings(&[("apply_user_budget_to_team_keys", JsonValue::Bool(true))]);
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "team_id": "t1", "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(!rig.call(PAID, &request).await);
    assert_eq!(
        rig.reader.queries(),
        vec![read("spend:user:u1", "1900", Some("50"))]
    );
}

#[tokio::test]
async fn team_key_opt_in_requires_a_boolean_true() {
    let rig = Rig::new(Vec::new()).with_settings(&[(
        "apply_user_budget_to_team_keys",
        JsonValue::String("true".to_owned()),
    )]);
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "team_id": "t1", "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(rig.call(PAID, &request).await);
}

#[tokio::test]
async fn team_budget_is_not_checked() {
    let rig = Rig::new(Vec::new());
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "team_id": "t1", "team_spend": 9999.0, "team_max_budget": 50.0}"#,
    );
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn stale_low_counter_is_verified_against_the_budget() {
    let rig = Rig::new(vec![Answer::StaleLow]);
    let request = with_key(
        r#"{"token": "hashed", "spend": 0.0, "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}"#,
    );
    assert!(!rig.call(PAID, &request).await);
    assert_eq!(
        rig.reader.queries(),
        vec![read("spend:user:u1", "1900", Some("50"))]
    );
}

#[tokio::test]
async fn spend_lookup_failure_denies_with_a_warning() {
    let rig = Rig::new(vec![Answer::Unavailable]);
    let request = with_key(r#"{"token": "hashed", "spend": 1.0, "max_budget": 50.0}"#);
    let (_guard, logs) = warnings();
    assert!(!rig.call(PAID, &request).await);
    assert_eq!(
        logs.messages(),
        vec![format!(
            "Skipping fallback to model={PAID}: budget lookup failed: {SPEND_FAILURE}"
        )]
    );
}

#[tokio::test]
async fn request_without_a_key_is_unrestricted() {
    let rig = Rig::new(Vec::new());
    assert!(rig.call(PAID, &BTreeMap::new()).await);
    let request = request_of(&[("metadata", r#"{"other": "value"}"#)]);
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn undecodable_key_metadata_is_unrestricted() {
    let rig = Rig::new(Vec::new());
    let request = request_of(&[("metadata", r#"{"user_api_key_auth": "oops"}"#)]);
    assert!(rig.call(PAID, &request).await);
}

#[tokio::test]
async fn litellm_metadata_carries_the_key_when_metadata_does_not() {
    let rig = Rig::new(vec![Answer::Recorded]);
    let request = request_of(&[(
        "litellm_metadata",
        r#"{"user_api_key_auth": {"token": "hashed", "spend": 0.0, "user_id": "u1", "user_spend": 1900.0, "user_max_budget": 50.0}}"#,
    )]);
    assert!(!rig.call(PAID, &request).await);
    assert_eq!(
        rig.reader.queries(),
        vec![read("spend:user:u1", "1900", Some("50"))]
    );
}

#[tokio::test]
async fn metadata_takes_precedence_over_litellm_metadata() {
    let rig = Rig::new(Vec::new());
    let request = request_of(&[
        (
            "metadata",
            r#"{"user_api_key_auth": {"token": "first", "spend": 0.0}}"#,
        ),
        (
            "litellm_metadata",
            r#"{"user_api_key_auth": {"token": "second", "spend": 1900.0, "max_budget": 50.0}}"#,
        ),
    ]);
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn enforcement_off_allows_a_paid_target() {
    let rig =
        Rig::new(Vec::new()).with_settings(&[("enforce_fallback_budget", JsonValue::Bool(false))]);
    let request = with_key(r#"{"token": "hashed", "spend": 1900.0, "max_budget": 50.0}"#);
    assert!(rig.call(PAID, &request).await);
    assert!(rig.reader.queries().is_empty());
}

#[tokio::test]
async fn module_instance_is_enforced_and_fails_closed() {
    let check = &ROUTER_FALLBACK_BUDGET_CHECK;
    assert!((check.is_enforced)(check.settings));
    let request = with_key(r#"{"token": "hashed", "spend": 1.0, "max_budget": 50.0}"#);
    let (_guard, logs) = warnings();
    assert!(!check.call(PAID, &request).await);
    assert_eq!(logs.messages().len(), 1);
    assert!(logs.messages()[0].starts_with(&format!("Skipping fallback to model={PAID}")));
}

#[tokio::test]
async fn module_instance_has_no_catalog_or_reader() {
    let check = &ROUTER_FALLBACK_BUDGET_CHECK;
    assert!(check.catalog.is_none());
    let token = token(r#"{"token": "hashed", "spend": 1.0, "max_budget": 50.0}"#);
    let error = check
        .within_budget_for_model(PAID, &token)
        .await
        .unwrap_err();
    assert!(matches!(error, CurrentSpendError::Unverifiable { .. }));
}

#[test]
fn module_instance_defers_to_the_pinned_defaults() {
    let settings = ROUTER_FALLBACK_BUDGET_CHECK.settings;
    assert!(settings.get("enforce_fallback_budget").is_none());
    assert!(settings.get("apply_user_budget_to_team_keys").is_none());
}

#[tokio::test]
async fn key_budget_read_comes_before_the_user_read() {
    let rig = Rig::new(vec![Answer::Recorded, Answer::Recorded]);
    let token = token(
        r#"{"token": "hashed", "spend": 1.0, "max_budget": 50.0, "user_id": "u1", "user_spend": 1.0, "user_max_budget": 50.0}"#,
    );
    assert!(rig.within_budget(PAID, &token).await);
    assert_eq!(
        rig.reader.queries(),
        vec![
            read("spend:key:hashed", "1", Some("50")),
            read("spend:user:u1", "1", Some("50")),
        ]
    );
}

#[tokio::test]
async fn absent_recorded_spends_read_as_zero() {
    let rig = Rig::new(vec![Answer::Recorded, Answer::Recorded]);
    let token = token(
        r#"{"token": "hashed", "max_budget": 50.0, "user_id": "u1", "user_max_budget": 50.0}"#,
    );
    assert!(rig.within_budget(PAID, &token).await);
    assert_eq!(
        rig.reader.queries(),
        vec![
            read("spend:key:hashed", "0", Some("50")),
            read("spend:user:u1", "0", Some("50")),
        ]
    );
}

#[tokio::test]
async fn key_denial_stops_before_the_user_read() {
    let rig = Rig::new(vec![Answer::Recorded]);
    let token = token(
        r#"{"token": "hashed", "spend": 50.0, "max_budget": 50.0, "user_id": "u1", "user_spend": 1.0, "user_max_budget": 50.0}"#,
    );
    assert!(!rig.within_budget(PAID, &token).await);
    assert_eq!(
        rig.reader.queries(),
        vec![read("spend:key:hashed", "50", Some("50"))]
    );
}
