use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::llm_classifier as section;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use betterlite_router::classifier_context::settings::ContextSettings;
use betterlite_router::complexity_scoring::classify::Scorer;
use betterlite_router::complexity_scoring::config as scoring_config;
use betterlite_router::llm_classifier::service::ClassifierService;
use betterlite_router::llm_classifier::settings::{Settings, SettingsInputs};
use betterlite_router::tier_definitions::model::TierSet;
use indexmap::IndexMap;
use serde_json::from_str;

use super::{Completion, Kind, Payload};
use crate::router_probes::error::OperationError;

const IMAGE_URL: &str = "data:image/png;base64,AAAA";
const JUDGE_MODEL: &str = "gpt-4o";

// the service over the caller's scripted completion and a millisecond clock the probe advances by hand
pub(super) fn service(
    payload: &Payload,
    completion: Arc<Completion>,
    clock: Arc<AtomicU64>,
) -> Result<ClassifierService, OperationError> {
    let scoring = scoring_config::Config::resolve(&scoring_input(payload)?)
        .map_err(|error| invalid(&error))?;
    let boundaries = scoring.tier_boundaries;
    let scorer = Scorer::new(scoring).map_err(|error| invalid(&error))?;
    let classifier = classifier_config(payload)?;
    let settings = Settings::resolve(&SettingsInputs {
        classifier: &classifier,
        tiers: &empty_tiers(),
        boundaries,
        heuristic_first_max_tier: payload.threshold.as_deref(),
        hybrid_boundary_margin: payload.margin.as_deref().map(number).transpose()?,
        classification_prompt: None,
        classification_examples: None,
        context: ContextSettings::default(),
        model_declares_vision_support: payload.inline_image,
    })
    .map_err(|error| invalid(&error))?;
    // the probe advances a millisecond counter, and the cooldown it compares against is in milliseconds too
    let millis = Arc::clone(&clock);
    let wall_clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(move || {
        let elapsed = millis.load(Ordering::SeqCst);
        f64::from(u32::try_from(elapsed).unwrap_or(u32::MAX))
    });
    Ok(ClassifierService::new(
        settings, scorer, completion, wall_clock,
    ))
}

fn scoring_input(payload: &Payload) -> Result<scoring_section::Config, OperationError> {
    Ok(scoring_section::Config {
        tier_models: None,
        complexity_thresholds: None,
        dimension_weights: Some(BTreeMap::from([
            ("codePresence".to_owned(), number(&payload.code_weight)?),
            (
                "simpleIndicators".to_owned(),
                number(&payload.simple_weight)?,
            ),
        ])),
        tier_boundaries: None,
        reasoning_override_min_score: None,
        code_keywords: Some(vec!["api".to_owned()]),
        reasoning_keywords: None,
        technical_keywords: None,
        custom_technical_keywords: None,
        simple_keywords: Some(vec!["hello".to_owned()]),
        default_model: None,
    })
}

fn classifier_config(payload: &Payload) -> Result<section::Config, OperationError> {
    Ok(section::Config {
        classifier_type: classifier_type(payload.kind),
        classifier_llm_config: Some(section::LlmConfig {
            model: JUDGE_MODEL.to_owned(),
            vision: section::VisionConfig {
                enabled: payload.inline_image,
                max_images: 1,
            },
            reasoning_effort: None,
            timeout_ms: 3000,
            circuit_breaker_enabled: true,
            cooldown_seconds: number(&payload.cooldown_millis)?,
            classification_rubric: None,
            system_prompt: None,
        }),
        classifier_fallback: section::ClassifierFallback::Heuristic,
    })
}

const fn classifier_type(kind: Kind) -> section::ClassifierType {
    match kind {
        Kind::Llm => section::ClassifierType::Llm,
        Kind::HeuristicFirst => section::ClassifierType::HeuristicFirst,
        Kind::Hybrid => section::ClassifierType::Hybrid,
    }
}

// the probed tier names are the built-in ladder, whose labels no custom definition replaces
const fn empty_tiers() -> TierSet {
    TierSet {
        definitions: None,
        pools: BTreeMap::new(),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

pub(super) fn image_message() -> Result<ChatMessage, OperationError> {
    let source = format!("{{\"type\":\"image_url\",\"image_url\":{{\"url\":\"{IMAGE_URL}\"}}}}");
    let part: ContentPart = from_str(&source).map_err(|error| invalid(&error))?;
    Ok(ChatMessage {
        role: Role::User,
        content: Some(MessageContent::Parts(vec![part])),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    })
}

pub(super) fn number(value: &str) -> Result<f64, OperationError> {
    value
        .parse::<f64>()
        .map_err(|_error| OperationError::InvalidRequest {
            message: format!("{value:?} is not a number"),
        })
}

pub(super) fn invalid(error: &dyn std::fmt::Display) -> OperationError {
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}
