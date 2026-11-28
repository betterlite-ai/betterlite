use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::fallback_plans::Settings;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::engine::{
    FallbackRun, RetrySettings, run as fallback_run,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::metadata;
use betterlite_router::fallback_observations::error_info::{
    fallback_error_info, fallback_errors_from_headers,
};
use betterlite_router::fallback_observations::headers::ATTEMPTED_FALLBACKS_HEADER;
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::policy::RetryPolicies;
use betterlite_router::router_core::headers::{
    Response, ensure_additional_headers_dict, prepare_response,
};
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_timeouts::plan::TimeoutPlan;
use betterlite_router::routing_timeouts::seconds::Seconds;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod script;
mod successors;
mod wire;

use self::script::{Checks, Scripted};
use self::successors::Ordinary;
use self::wire::{Call, ErrorField, Fields, Payload};

const BACKOFF: BackoffSettings = BackoffSettings {
    initial_retry_delay: 0.5,
    max_retry_delay: 8.0,
    jitter: 0.75,
    min_timeout: 0.0,
};
// Router(max_fallbacks=5), the default the Python case model declares
const DEFAULT_MAX_FALLBACKS: i64 = 5;
const DEADLINE_SECONDS: u64 = 600;

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

pub(crate) fn run(
    input: &Input,
    random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    // a paused clock lets the deadline count without a real wait
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let output = runtime.block_on(scenario(&input.0, random))?;
    // LiteLLM raises when random() has no injected draw left, and the fallback sample must not hide that
    if random.exhausted {
        return Err(OperationError::SamplesExhausted {
            message: "the request has no sample left for this draw".to_owned(),
        });
    }
    Ok(ProbeOutput::FallbackAttempts(Output(Box::new(output))))
}

async fn scenario(
    input: &Payload,
    random: &mut InjectedRandom<'_>,
) -> Result<Fields, OperationError> {
    let tables = Tables::load();
    let names = tables.provider_names();
    let settings = settings(input);
    let plan = timeout_plan()?;
    let policies = RetryPolicies::default();
    let checks = Checks {
        denied: input.denied.clone(),
        over: input.over_budget.clone(),
        logs: Mutex::default(),
    };
    let mut kwargs = request(input);
    let mut source = Scripted {
        steps: input.steps.iter().copied().collect(),
        calls: Vec::new(),
        record: input.record.clone(),
        metadata_key: metadata::router_metadata_key(Some(input.original_function.name())),
    };
    let mut successors = Ordinary {
        chains: input.chains.clone(),
    };
    let retry = RetrySettings {
        router_num_retries: 0_i64,
        policies: &policies,
        backoff: BACKOFF,
        plan: &plan,
    };
    let fallback = FallbackRun {
        settings: &settings,
        names: &names,
        retry,
        access: Some(&checks),
        budget: Some(&checks),
        observers: &[],
    };
    let answer = fallback_run(&mut source, &mut successors, &mut kwargs, &fallback, random).await;
    Ok(reported(answer, source.calls, checks.lists()))
}

fn settings(input: &Payload) -> Settings {
    Settings {
        fallbacks: input.chains.clone(),
        context_window_fallbacks: Vec::new(),
        content_policy_fallbacks: Vec::new(),
        max_fallbacks: input.max_fallbacks.unwrap_or(DEFAULT_MAX_FALLBACKS),
    }
}

// Router(model_list=[...]) with the provider names its chain resolution reads
struct Tables {
    catalog: Arc<ModelCatalog>,
    names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
}

impl Tables {
    fn load() -> Self {
        Self {
            catalog: BundledCatalog::default().get(),
            names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::load(),
        }
    }

    fn provider_names(&self) -> ProviderNames<'_> {
        ProviderNames {
            catalog: &self.catalog,
            known_model_names: &self.names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: &self.registry,
        }
    }
}

fn timeout_plan() -> Result<TimeoutPlan, OperationError> {
    let deadline = Instant::now()
        .into_std()
        .checked_add(Duration::from_secs(DEADLINE_SECONDS))
        .ok_or_else(|| OperationError::InvalidRequest {
            message: "the probe deadline does not fit an instant".to_owned(),
        })?;
    Ok(TimeoutPlan {
        deadline,
        attempt: Seconds(600.0_f64),
        stream: None,
        cancellation: CancellationToken::new(),
    })
}

// the wrapper's kwargs: the model, the router bucket it stamps and the caller's own body
fn request(input: &Payload) -> JsonMap {
    let metadata_key = metadata::router_metadata_key(Some(input.original_function.name()));
    let mut kwargs = JsonMap::new();
    kwargs.insert(String::from("model"), Json::Text(input.model.clone()));
    let mut bucket = JsonMap::new();
    bucket.insert(String::from("model_group"), Json::Text(input.model.clone()));
    bucket.insert(String::from("model_group_alias"), Json::Null);
    kwargs.insert(metadata_key.to_owned(), Json::Object(bucket));
    for (key, value) in &input.body {
        kwargs.insert(key.clone(), value.clone());
    }
    kwargs.insert(
        String::from("original_function"),
        Json::Text(input.original_function.name().to_owned()),
    );
    if input.include_fallback_errors {
        kwargs.insert(String::from("include_fallback_errors"), Json::Bool(true));
    }
    kwargs
}

fn reported(
    answer: Result<Response, FallbackError>,
    calls: Vec<Call>,
    (access, budget): (Vec<String>, Vec<String>),
) -> Fields {
    let mut output = Fields {
        calls,
        access,
        budget,
        attempted: None,
        errors: Vec::new(),
        error: None,
    };
    match answer {
        Ok(response) => response_fields(&mut output, response),
        Err(error) => {
            let info = fallback_error_info(&error.class());
            output.error = Some(ErrorField {
                kind: info.error_type,
                code: info.code,
            });
        }
    }
    output
}

fn response_fields(output: &mut Fields, response: Response) {
    let Some(prepared) = prepare_response(response) else {
        return;
    };
    let headers = ensure_additional_headers_dict(&prepared.hidden_params());
    output.attempted = header_integer(&headers, ATTEMPTED_FALLBACKS_HEADER);
    output.errors = fallback_errors_from_headers(&headers)
        .iter()
        .map(error_field)
        .collect();
}

fn error_field(object: &JsonObject) -> ErrorField {
    ErrorField {
        kind: text(object.get("type")).unwrap_or_default(),
        code: text(object.get("code")),
    }
}

fn text(value: Option<&Json>) -> Option<String> {
    match value {
        Some(Json::Text(text)) => Some(text.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn header_integer(headers: &AdditionalHeaders, name: &str) -> Option<i64> {
    match headers.get(name) {
        Some(Json::Number(number)) => number.as_i64(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
