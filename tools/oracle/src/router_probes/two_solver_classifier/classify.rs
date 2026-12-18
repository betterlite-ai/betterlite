use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::llm_classifier as section;
use betterlite_router::capability_classifier::decision::LlmV2Forecast;
use betterlite_router::classifier_context::settings::ContextSettings;
use betterlite_router::complexity_scoring::config::TierBoundaries;
use betterlite_router::llm_classifier::call::{ClassifierCallError, ClassifierReply};
use betterlite_router::llm_classifier::service::ClassifierRequest;
use betterlite_router::llm_classifier::settings::SettingsInputs;
use betterlite_router::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use betterlite_router::two_solver_classifier::call::{SolverCall, SolverCompletion};
use betterlite_router::two_solver_classifier::config::Config;
use betterlite_router::two_solver_classifier::outcome::SolverOutcome;
use betterlite_router::two_solver_classifier::service::TwoSolverService;
use betterlite_router::two_solver_classifier::settings::SolverSettings;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio::runtime::Builder;

use crate::router_probes::error::OperationError;

use super::wire::{Call, Classification, Forecast, Leg, Outcome, Payload, Task};
use super::{checked_config, reply_bytes, require};

pub(super) fn run(payload: &Payload) -> Result<Classification, OperationError> {
    let task = require(payload.task.as_ref(), "task")?;
    let settings = resolve_settings(payload)?;
    let script = Arc::new(Script {
        reply: scripted_reply(task, payload)?,
        calls: Mutex::default(),
    });
    let service = TwoSolverService::new(
        settings,
        Arc::<Script>::clone(&script),
        Arc::new(|| 0.0_f64),
    );
    let runtime = Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(invalid)?;
    let request = ClassifierRequest {
        prompt: &task.prompt,
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: task.encrypted_task.as_ref(),
    };
    let mut outcomes = Vec::new();
    let attempts = if task.timeout { 2_u8 } else { 1_u8 };
    for _ in 0..attempts {
        let result = runtime
            .block_on(service.classify(&request))
            .map_err(invalid)?;
        outcomes.push(Outcome::from(result));
    }
    let calls = script
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(Classification { calls, outcomes })
}

fn scripted_reply(
    task: &Task,
    payload: &Payload,
) -> Result<Option<ClassifierReply>, OperationError> {
    if task.timeout {
        return Ok(None);
    }
    let bytes = reply_bytes(require(payload.reply.as_ref(), "reply")?)?;
    let cost = task
        .cost
        .as_deref()
        .map(str::parse::<Decimal>)
        .transpose()
        .map_err(invalid)?;
    Ok(Some(ClassifierReply {
        content: String::from_utf8(bytes).map_err(invalid)?,
        cost,
    }))
}

fn resolve_settings(payload: &Payload) -> Result<SolverSettings, OperationError> {
    let config = checked_config(require(payload.config.as_ref(), "config")?)?
        .ok_or_else(|| invalid("invalid solver config"))?;
    let tiers = solver_tiers(payload, &config)?;
    let classifier = section::Config {
        classifier_type: section::ClassifierType::LlmV2,
        classifier_fallback: section::ClassifierFallback::Heuristic,
        classifier_llm_config: Some(section::LlmConfig {
            model: "gpt-4o".to_owned(),
            vision: section::VisionConfig::default(),
            reasoning_effort: None,
            timeout_ms: section::DEFAULT_TIMEOUT_MS,
            circuit_breaker_enabled: true,
            cooldown_seconds: section::DEFAULT_COOLDOWN_SECONDS,
            system_prompt: None,
            classification_rubric: None,
        }),
    };
    let inputs = SettingsInputs {
        classifier: &classifier,
        tiers: &tiers,
        boundaries: TierBoundaries {
            simple_medium: 0.1_f64,
            medium_complex: 0.2_f64,
            complex_reasoning: 0.3_f64,
        },
        heuristic_first_max_tier: None,
        hybrid_boundary_margin: None,
        classification_prompt: None,
        classification_examples: None,
        context: ContextSettings::default(),
        model_declares_vision_support: false,
    };
    SolverSettings::resolve(&inputs, &config).map_err(invalid)
}

fn solver_tiers(payload: &Payload, config: &Config) -> Result<TierSet, OperationError> {
    let pool = |model_name: &str| {
        TierPool::Single(TierModelEntry {
            model_name: model_name.to_owned(),
            params: IndexMap::new(),
        })
    };
    let efficient = require(payload.efficient_model.as_ref(), "efficient_model")?;
    let capable = require(payload.capable_model.as_ref(), "capable_model")?;
    Ok(TierSet {
        pools: BTreeMap::from([
            (config.efficient_tier.clone(), pool(efficient)),
            (config.capable_tier.clone(), pool(capable)),
        ]),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
        definitions: None,
    })
}

fn invalid<Source: Display>(source: Source) -> OperationError {
    OperationError::InvalidRequest {
        message: source.to_string(),
    }
}

struct Script {
    reply: Option<ClassifierReply>,
    calls: Mutex<Vec<Call>>,
}

#[async_trait]
impl SolverCompletion for Script {
    async fn complete(&self, call: &SolverCall) -> Result<ClassifierReply, ClassifierCallError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Call::from(call));
        self.reply.clone().ok_or(ClassifierCallError::Timeout)
    }
}

impl From<&SolverCall> for Call {
    fn from(call: &SolverCall) -> Self {
        let native = call.native.as_ref();
        let chat = native.is_none();
        Self {
            leg: if chat { Leg::Chat } else { Leg::Native },
            model: call.model.clone(),
            messages: chat.then(|| call.messages.clone()),
            response_format: chat.then(|| call.response_format.clone()),
            input_items: native.map(|payload| payload.input.clone()),
            instructions: native.and_then(|payload| payload.instructions.clone()),
            text: native.and_then(|payload| payload.text.clone()),
            max_tokens: chat.then_some(call.max_output_tokens),
            max_output_tokens: native.map(|_| call.max_output_tokens),
            timeout: call.timeout.as_secs(),
            stream: SolverCall::STREAM,
            num_retries: SolverCall::NUM_RETRIES,
            disable_fallbacks: SolverCall::DISABLE_FALLBACKS,
        }
    }
}

impl From<SolverOutcome> for Outcome {
    fn from(result: SolverOutcome) -> Self {
        Self {
            tier: result.tier.name().to_owned(),
            signals: result.signals,
            cause: result.cause,
            classifier_cost: result.classifier_cost.map(|cost| format!("{cost:.6}")),
            forecast: result.forecast.map(Forecast::from),
        }
    }
}

impl From<LlmV2Forecast> for Forecast {
    fn from(forecast: LlmV2Forecast) -> Self {
        Self {
            efficient_p_solve: format!("{:.6}", forecast.efficient_p_solve),
            capable_p_solve: format!("{:.6}", forecast.capable_p_solve),
            efficient: format!("{:.6}", forecast.efficient),
            capable: format!("{:.6}", forecast.capable),
            max_quality_gap: format!("{:.6}", forecast.max_quality_gap),
            calibration_version: forecast.calibration_version,
        }
    }
}
