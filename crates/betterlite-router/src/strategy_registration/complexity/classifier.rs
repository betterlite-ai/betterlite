use std::sync::Arc;

use betterlite_config::sections::capability_forecast as capability_section;

use super::ComplexityDeclaration;
use super::gateway::{GatewayClassifiers, GatewayInputs, SolverClassifier};
use crate::capability_classifier::service::CapabilityService;
use crate::capability_classifier::settings::{
    Settings as CapabilitySettings, SettingsInputs as CapabilityInputs,
};
use crate::capability_classifier::validation::{
    validate_config, validate_prompt_policy, validate_tiers,
};
use crate::capability_forecast::config::{Calibration, Config as CapabilityConfig, ResponseFormat};
use crate::classifier_context::settings::ContextSettings;
use crate::complexity_config::Resolved;
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config::Config as ScoringConfig;
use crate::jev_classifier::service::JevClassifierService;
use crate::llm_classifier::service::ClassifierService;
use crate::llm_classifier::settings::{Settings, SettingsInputs};
use crate::semantic_router::service::RouteEmbedder;
use crate::strategy_registration::Ports;
use crate::strategy_registration::error::RegistrationError;
use crate::tier_artifact_predictor::artifact::resolve_tier_artifact;
use crate::tier_artifact_predictor::predictor::{TierArtifactPredictor, TierSuccessPredictor};
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::two_solver_classifier::error::TwoSolverError;

pub enum Classifier {
    Scorer(Box<Scorer>),
    Predictor(Box<TierArtifactPredictor>),
    Llm(Box<ClassifierService>),
    Capability(Box<CapabilityService>),
    LlmV2(Box<SolverClassifier>),
    Jev(Box<JevClassifierService>),
}

// the classifier prompt, format and circuit __init__ prepares; no classifier call happens here
pub(super) fn classifier<E>(
    ports: &Ports<E>,
    declared: &ComplexityDeclaration,
    resolved: &Resolved,
) -> Result<(Classifier, ScoringConfig), RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let kind = ClassifierKind::from(declared.classifier.classifier_type);
    let capability = declared.capability.as_ref().map(capability_config);
    validate_config(kind, capability.as_ref())?;
    validate_model(kind, declared, resolved)?;
    let mut scoring = ScoringConfig::resolve(&declared.scoring)?;
    scoring
        .custom_dimensions
        .clone_from(&resolved.dimensions.dimensions);
    let built = match kind {
        ClassifierKind::Llm | ClassifierKind::HeuristicFirst | ClassifierKind::Hybrid => {
            llm_service(ports, declared, resolved, scoring.clone(), kind)
                .map(Box::new)
                .map(Classifier::Llm)
        }
        ClassifierKind::Capability => capability_service(ports, declared, resolved, capability)
            .map(Box::new)
            .map(Classifier::Capability),
        ClassifierKind::LlmV2 | ClassifierKind::Jev => {
            let inputs = gateway_inputs(ports, declared, resolved, &scoring);
            gateway_classifier(ports.gateway.as_ref(), inputs, kind)
        }
        ClassifierKind::HeuristicV2 => {
            let config = declared
                .predictor
                .as_ref()
                .ok_or(RegistrationError::ClassifierUnavailable { kind })?;
            let artifact = resolve_tier_artifact(&config.artifact)?;
            let success = TierSuccessPredictor::new(artifact, config.success_threshold)?;
            let predictor = TierArtifactPredictor::new(success)?;
            Ok(Classifier::Predictor(Box::new(predictor)))
        }
        ClassifierKind::Heuristic | ClassifierKind::Custom => {
            Ok(Classifier::Scorer(Box::new(Scorer::new(scoring.clone())?)))
        }
    }?;
    Ok((built, scoring))
}

// what the gateway's llm_v2 and jev builders read from this router's registration
fn gateway_inputs<'input, E>(
    ports: &Ports<E>,
    declared: &'input ComplexityDeclaration,
    resolved: &'input Resolved,
    scoring: &ScoringConfig,
) -> GatewayInputs<'input>
where
    E: RouteEmbedder + 'static,
{
    GatewayInputs {
        declared,
        llm: llm_inputs(declared, resolved, scoring),
        resolved,
        scoring: scoring.clone(),
        clock: Arc::clone(&ports.clock),
    }
}

// the gateway builds the llm_v2 and jev clients, and a registration without one refuses both kinds
fn gateway_classifier(
    gateway: Option<&Arc<dyn GatewayClassifiers>>,
    inputs: GatewayInputs<'_>,
    kind: ClassifierKind,
) -> Result<Classifier, RegistrationError> {
    let Some(builder) = gateway else {
        return Err(RegistrationError::ClassifierUnavailable { kind });
    };
    if kind == ClassifierKind::Jev {
        return Ok(Classifier::Jev(Box::new(builder.jev(inputs)?)));
    }
    Ok(Classifier::LlmV2(Box::new(builder.llm_v2(inputs)?)))
}

// the inputs the llm classifiers' settings resolve from, shared by llm, llm_v2 and the hybrids
fn llm_inputs<'input>(
    declared: &'input ComplexityDeclaration,
    resolved: &'input Resolved,
    scoring: &ScoringConfig,
) -> SettingsInputs<'input> {
    SettingsInputs {
        classifier: &declared.classifier,
        tiers: &resolved.tiers,
        boundaries: scoring.tier_boundaries,
        heuristic_first_max_tier: resolved.heuristic_first_max_tier.as_deref(),
        hybrid_boundary_margin: resolved.hybrid_boundary_margin,
        classification_prompt: resolved.classification_prompt.as_deref(),
        classification_examples: resolved.classification_examples.as_deref(),
        context: ContextSettings::from_config(&declared.context),
        model_declares_vision_support: declared.classifier_vision,
    }
}

fn validate_model(
    kind: ClassifierKind,
    declared: &ComplexityDeclaration,
    resolved: &Resolved,
) -> Result<(), RegistrationError> {
    if kind != ClassifierKind::LlmV2 && declared.two_solver.is_some() {
        return Err(RegistrationError::TwoSolver(
            TwoSolverError::ConfigWithoutType,
        ));
    }
    if !kind.uses_llm() {
        return Ok(());
    }
    let llm = declared
        .classifier
        .classifier_llm_config
        .as_ref()
        .ok_or(RegistrationError::MissingClassifierModel { kind })?;
    if kind == ClassifierKind::LlmV2
        && (resolved.classification_prompt.is_some()
            || resolved.classification_examples.is_some()
            || llm.system_prompt.is_some()
            || llm.classification_rubric.is_some())
    {
        return Err(RegistrationError::TwoSolver(TwoSolverError::PromptOverride));
    }
    Ok(())
}

fn llm_service<E>(
    ports: &Ports<E>,
    declared: &ComplexityDeclaration,
    resolved: &Resolved,
    scoring: ScoringConfig,
    kind: ClassifierKind,
) -> Result<ClassifierService, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let completion = ports
        .classifier
        .as_ref()
        .ok_or(RegistrationError::ClassifierUnavailable { kind })?;
    let settings = Settings::resolve(&llm_inputs(declared, resolved, &scoring))?;
    Ok(ClassifierService::new(
        settings,
        Scorer::new(scoring)?,
        Arc::clone(completion),
        Arc::clone(&ports.clock),
    ))
}

fn capability_service<E>(
    ports: &Ports<E>,
    declared: &ComplexityDeclaration,
    resolved: &Resolved,
    capability: Option<CapabilityConfig>,
) -> Result<CapabilityService, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let kind = ClassifierKind::Capability;
    let input = &declared.classifier;
    validate_prompt_policy(
        input.classifier_llm_config.as_ref(),
        resolved.classification_prompt.as_deref(),
        resolved.classification_examples.as_deref(),
        ClassifierFallback::from(input.classifier_fallback),
    )?;
    let completion = ports
        .capability
        .as_ref()
        .ok_or(RegistrationError::ClassifierUnavailable { kind })?;
    // validate_config already refused a capability router without its config
    let Some(config) = capability else {
        return Err(RegistrationError::ClassifierUnavailable { kind });
    };
    let checked = config.validate()?;
    validate_tiers(&checked, &resolved.tiers)?;
    let settings = CapabilitySettings::resolve(&CapabilityInputs {
        classifier: &declared.classifier,
        capability: &checked,
        model_declares_vision_support: declared.classifier_vision,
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
