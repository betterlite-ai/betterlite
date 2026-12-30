use std::fmt::Display;
use std::sync::Arc;

use betterlite_config::sections::llm_classifier as section;
use betterlite_router::capability_classifier::service::CapabilityService;
use betterlite_router::capability_classifier::settings::{Settings, SettingsInputs};
use betterlite_router::capability_forecast::config::{Config, ResponseFormat};
use betterlite_router_ports::classifier_ports::RouterClassifier;

use super::wire::Payload;
use crate::router_probes::error::OperationError;

// the production service over the router classifier and a clock the circuit never advances
pub(super) fn service(
    payload: &Payload,
    completion: Arc<RouterClassifier>,
) -> Result<CapabilityService, OperationError> {
    let classifier = classifier_config();
    let capability = capability_config(payload)?;
    let settings = Settings::resolve(&SettingsInputs {
        classifier: &classifier,
        capability: &capability,
        model_declares_vision_support: false,
    })
    .map_err(|error| invalid(&error))?;
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 0.0_f64);
    Ok(CapabilityService::new(settings, completion, clock))
}

fn classifier_config() -> section::Config {
    section::Config {
        classifier_type: section::ClassifierType::Capability,
        classifier_llm_config: Some(section::LlmConfig {
            model: "gpt-4o".to_owned(),
            vision: section::VisionConfig {
                enabled: false,
                max_images: 1,
            },
            reasoning_effort: None,
            timeout_ms: 3000,
            circuit_breaker_enabled: false,
            cooldown_seconds: 30.0_f64,
            classification_rubric: None,
            system_prompt: None,
        }),
        classifier_fallback: section::ClassifierFallback::Heuristic,
    }
}

fn capability_config(payload: &Payload) -> Result<Config, OperationError> {
    let config = Config {
        efficient_tier: "SIMPLE".to_owned(),
        capable_tier: "COMPLEX".to_owned(),
        base_threshold: 0.5_f64,
        threshold_step: 0.0_f64,
        max_output_tokens: payload.max_output_tokens,
        calibration: None,
        response_format: ResponseFormat::JsonSchema,
    };
    config.validate().map_err(|error| invalid(&error))
}

pub(super) fn invalid(error: &dyn Display) -> OperationError {
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}
