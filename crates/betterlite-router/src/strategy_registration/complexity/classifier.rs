use std::sync::Arc;

use betterlite_config::sections::capability_forecast as capability_section;

use super::ComplexityDeclaration;
use crate::capability_classifier::service::CapabilityService;
use crate::capability_classifier::settings::{
    Settings as CapabilitySettings, SettingsInputs as CapabilityInputs,
};
use crate::capability_classifier::validation::{validate_config, validate_tiers};
use crate::capability_forecast::config::{Calibration, Config as CapabilityConfig, ResponseFormat};
use crate::classifier_context::settings::ContextSettings;
use crate::complexity_config::Resolved;
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config::TierBoundaries;
use crate::llm_classifier::service::ClassifierService;
use crate::llm_classifier::settings::{Settings, SettingsInputs};
use crate::semantic_router::service::RouteEmbedder;
use crate::strategy_registration::Ports;
use crate::strategy_registration::error::RegistrationError;
use crate::tier_definitions::checks::ClassifierKind;

// the classifier one router calls: the local scorer, the LLM classifier service or the capability service
pub enum Classifier {
    Scorer(Scorer),
    Llm(ClassifierService),
    Capability(CapabilityService),
}

pub(super) struct ClassifierParts<'parts> {
    pub(super) declared: &'parts ComplexityDeclaration,
    pub(super) resolved: &'parts Resolved,
    pub(super) boundaries: TierBoundaries,
    pub(super) scorer: Scorer,
}

// the classifier prompt, format and circuit __init__ prepares; no classifier call happens here
pub(super) fn classifier<E>(
    ports: &Ports<E>,
    parts: ClassifierParts<'_>,
) -> Result<Classifier, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let declared = parts.declared;
    let kind = ClassifierKind::from(declared.classifier.classifier_type);
    let capability = declared.capability.as_ref().map(capability_config);
    validate_config(kind, capability.as_ref())?;
    if kind.uses_llm() && declared.classifier.classifier_llm_config.is_none() {
        return Err(RegistrationError::MissingClassifierModel { kind });
    }
    match kind {
        ClassifierKind::Llm | ClassifierKind::HeuristicFirst | ClassifierKind::Hybrid => {
            llm_service(ports, parts, kind).map(Classifier::Llm)
        }
        ClassifierKind::Capability => {
            capability_service(ports, &parts, capability).map(Classifier::Capability)
        }
        // llm_v2 and jev build their own clients, which B10489 adds here
        ClassifierKind::LlmV2 | ClassifierKind::Jev => {
            Err(RegistrationError::ClassifierUnavailable { kind })
        }
        ClassifierKind::Heuristic | ClassifierKind::HeuristicV2 | ClassifierKind::Custom => {
            Ok(Classifier::Scorer(parts.scorer))
        }
    }
}

fn llm_service<E>(
    ports: &Ports<E>,
    parts: ClassifierParts<'_>,
    kind: ClassifierKind,
) -> Result<ClassifierService, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let completion = ports
        .classifier
        .as_ref()
        .ok_or(RegistrationError::ClassifierUnavailable { kind })?;
    let declared = parts.declared;
    let settings = Settings::resolve(&SettingsInputs {
        classifier: &declared.classifier,
        tiers: &parts.resolved.tiers,
        boundaries: parts.boundaries,
        heuristic_first_max_tier: parts.resolved.heuristic_first_max_tier.as_deref(),
        hybrid_boundary_margin: parts.resolved.hybrid_boundary_margin,
        classification_prompt: parts.resolved.classification_prompt.as_deref(),
        classification_examples: parts.resolved.classification_examples.as_deref(),
        context: ContextSettings::from_config(&declared.context),
        model_declares_vision_support: declared.classifier_vision,
    })?;
    Ok(ClassifierService::new(
        settings,
        parts.scorer,
        Arc::clone(completion),
        Arc::clone(&ports.clock),
    ))
}

fn capability_service<E>(
    ports: &Ports<E>,
    parts: &ClassifierParts<'_>,
    capability: Option<CapabilityConfig>,
) -> Result<CapabilityService, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let kind = ClassifierKind::Capability;
    let completion = ports
        .capability
        .as_ref()
        .ok_or(RegistrationError::ClassifierUnavailable { kind })?;
    // validate_config already refused a capability router without its config
    let Some(declared) = capability else {
        return Err(RegistrationError::ClassifierUnavailable { kind });
    };
    let checked = declared.validate()?;
    validate_tiers(&checked, &parts.resolved.tiers)?;
    let settings = CapabilitySettings::resolve(&CapabilityInputs {
        classifier: &parts.declared.classifier,
        capability: &checked,
        model_declares_vision_support: parts.declared.classifier_vision,
    })?;
    Ok(CapabilityService::new(
        settings,
        Arc::clone(completion),
        Arc::clone(&ports.clock),
    ))
}

fn capability_config(section: &capability_section::Config) -> CapabilityConfig {
    CapabilityConfig {
        efficient_tier: section.efficient_tier.clone(),
        capable_tier: section.capable_tier.clone(),
        base_threshold: section.base_threshold,
        threshold_step: section.threshold_step,
        max_output_tokens: section.max_output_tokens,
        calibration: section.calibration.as_ref().map(|calibration| Calibration {
            version: calibration.version.clone(),
            slope: calibration.slope,
            intercept: calibration.intercept,
        }),
        response_format: match section.response_format {
            capability_section::ResponseFormat::JsonSchema => ResponseFormat::JsonSchema,
            capability_section::ResponseFormat::JsonObject => ResponseFormat::JsonObject,
        },
    }
}
