use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReadFailure, SpendReader};
use betterlite_auth::auth_pricing::cache::ZeroCostCache;
use betterlite_auth::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError,
};
use betterlite_auth::current_spend::{CurrentSpendError, SpendQuery};
use betterlite_auth::fallback_budget::{RouterFallbackBudgetCheck, enforced_by_general_settings};
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Deserialize;
use serde_json::{Number, Value, json};
use tokio::runtime::Builder;
use tracing::field::{Field, Visit};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;

const FREE_MODEL: &str = "free-model";
const FREE_MODEL_ID: &str = "free-model-id";
const SPEND_FAILURE: &str = "spend counter unavailable";

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    model: String,
    #[serde(default)]
    settings: BTreeMap<String, JsonValue>,
    #[serde(default)]
    metadata: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    litellm_metadata: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    spend_mode: SpendMode,
}

impl Call {
    // _user_api_key_auth_from_request's field order, with the token under user_api_key_auth as add_litellm_data_to_request writes it
    fn request(&self) -> BTreeMap<String, JsonData> {
        let mut request = BTreeMap::new();
        if let Some(token) = &self.metadata {
            request.insert("metadata".to_owned(), with_key(token));
        }
        if let Some(token) = &self.litellm_metadata {
            request.insert("litellm_metadata".to_owned(), with_key(token));
        }
        request
    }
}

fn with_key(token: &BTreeMap<String, JsonData>) -> JsonData {
    JsonData::Object(BTreeMap::from([(
        "user_api_key_auth".to_owned(),
        JsonData::Object(token.clone()),
    )]))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SpendMode {
    #[default]
    Cold,
    Stale,
    Failing,
}

struct RecordedRead {
    counter_key: String,
    fallback_spend: Decimal,
    max_budget: Option<Decimal>,
    fallback_authoritative: bool,
}

fn recorded(query: &SpendQuery<'_>) -> RecordedRead {
    RecordedRead {
        counter_key: query.counter_key.to_owned(),
        fallback_spend: query.fallback_spend,
        max_budget: query.max_budget,
        fallback_authoritative: query.fallback_authoritative,
    }
}

// the case-scripted get_current_spend: a cold counter reads the recorded spend, a stale-low one hides it from a caller that passes no budget
#[derive(Default)]
struct ScriptedSpend {
    mode: Mutex<SpendMode>,
    reads: Mutex<Vec<RecordedRead>>,
}

impl ScriptedSpend {
    fn start(&self, mode: SpendMode) {
        *self.mode.lock().unwrap_or_else(PoisonError::into_inner) = mode;
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn take_reads(&self) -> Vec<RecordedRead> {
        std::mem::take(&mut *self.reads.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl SpendReader for ScriptedSpend {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        let mode = *self.mode.lock().unwrap_or_else(PoisonError::into_inner);
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(recorded(query));
        match mode {
            SpendMode::Failing => Err(CurrentSpendError::Cache(SpendReadFailure {
                message: SPEND_FAILURE.to_owned(),
            })),
            SpendMode::Cold => Ok(query.fallback_spend),
            SpendMode::Stale => Ok(if query.max_budget.is_some() {
                query.fallback_spend
            } else {
                Decimal::ZERO
            }),
        }
    }
}

// the model world the Python cases build from Router(model_list=[FREE_MODEL]): the free group is explicitly priced at zero
#[derive(Debug)]
struct ScriptedCatalog {
    costs: BTreeMap<String, JsonObject>,
}

impl ScriptedCatalog {
    fn new() -> Self {
        let entry = JsonObject::from([("input_cost_per_token".to_owned(), Json::Null)]);
        Self {
            costs: BTreeMap::from([(FREE_MODEL_ID.to_owned(), entry)]),
        }
    }
}

impl PricingCatalog for ScriptedCatalog {
    fn model_group_info(&self, model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        if model != FREE_MODEL {
            return Ok(None);
        }
        Ok(Some(ModelGroupCosts {
            input_cost_per_token: Some(Money::Finite(Decimal::ZERO)),
            output_cost_per_token: Some(Money::Finite(Decimal::ZERO)),
        }))
    }

    fn model_list(&self, model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        if model != FREE_MODEL {
            return Ok(Vec::new());
        }
        Ok(vec![PricingDeployment {
            litellm_params: JsonObject::new(),
            model_info: JsonObject::from([("id".to_owned(), Json::Text(FREE_MODEL_ID.to_owned()))]),
        }])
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

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Warnings {
    fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn messages(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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

impl<Inner: Subscriber> Layer<Inner> for Warnings {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        if *event.metadata().level() != Level::WARN {
            return;
        }
        let mut message = Message::default();
        event.record(&mut message);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message.0);
    }
}

fn amount(value: &Decimal) -> Value {
    value
        .to_f64()
        .and_then(Number::from_f64)
        .map_or(Value::Null, Value::Number)
}

fn read_value(read: &RecordedRead) -> Value {
    json!({
        "counter_key": &read.counter_key,
        "fallback_spend": amount(&read.fallback_spend),
        "max_budget": read.max_budget.as_ref().map_or(Value::Null, amount),
        "fallback_authoritative": read.fallback_authoritative,
    })
}

fn answer_value(allowed: bool, reads: &[RecordedRead], warnings: &[String]) -> Value {
    json!({
        "allowed": allowed,
        "reads": reads.iter().map(read_value).collect::<Vec<Value>>(),
        "warnings": warnings,
    })
}

async fn answer_calls(input: &Input, warnings: &Warnings) -> HelperResult {
    let spend = ScriptedSpend::default();
    let catalog = ScriptedCatalog::new();
    let mut settings = SettingsStore::from(Section::GeneralSettings);
    let mut answers = Vec::with_capacity(input.calls.len());
    for call in &input.calls {
        warnings.clear();
        settings.apply_runtime_values(call.settings.clone());
        spend.start(call.spend_mode);
        let check = RouterFallbackBudgetCheck {
            is_enforced: enforced_by_general_settings,
            settings: &settings,
            spend: &spend,
            catalog: Some(&catalog),
        };
        let allowed = check.call(&call.model, &call.request()).await;
        let reads = spend.take_reads();
        let messages = warnings.messages();
        answers.push(answer_value(allowed, &reads, &messages));
    }
    Ok(json!(answers))
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let warnings = Warnings::default();
        with_default(registry().with(warnings.clone()), || {
            runtime.block_on(answer_calls(input, &warnings))
        })
    }
}
