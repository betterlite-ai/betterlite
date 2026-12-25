use betterlite_router::complexity_evaluation::dataset::{
    CaseOutcome, FailureRecord, classify, pinned_corpus, run as run_cases,
};
use betterlite_router::fuse_presets::{FusePresetCatalog, get_fuse_presets};
use betterlite_server::routing::complexity_evaluation::validated_presets;
use serde::{Deserialize, Serialize};

use self::wire::{
    AccuracyRecord, CaseRecord, ClassificationOutput, FailureOutput, Fields, Function, Payload,
    ReportOutput,
};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod wire;

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let payload = &input.0;
    let mut fields = Fields::default();
    match payload.function {
        Function::Classifications | Function::Accuracy | Function::Report => {
            evaluation_fields(payload.function, &mut fields)?;
        }
        Function::Classify => {
            let prompt = required(payload.prompt.as_deref(), "prompt")?;
            fields.classification = Some(classification(prompt, payload.system_prompt.as_deref())?);
        }
        Function::Presets => {
            fields.catalogs =
                Some(
                    validated_presets().map_err(|error| OperationError::InvalidRequest {
                        message: error.to_string(),
                    })?,
                );
        }
        Function::Preset => {
            let preset_id = required(payload.preset_id.as_deref(), "preset_id")?;
            let presets = validated_presets().map_err(|error| OperationError::InvalidRequest {
                message: error.to_string(),
            })?;
            fields.preset = presets.get(preset_id).cloned();
        }
        Function::FuseCatalog => {
            let catalog = get_fuse_presets().map_err(|error| OperationError::InvalidRequest {
                message: error.to_string(),
            })?;
            fields.fuse_catalog = Some(FusePresetCatalog::clone(catalog.as_ref()));
        }
    }
    Ok(ProbeOutput::ComplexityEvaluation(Output(Box::new(fields))))
}

fn evaluation_fields(function: Function, fields: &mut Fields) -> Result<(), OperationError> {
    let corpus = pinned_corpus().map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
    let scored = run_cases(&corpus.cases).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
    match function {
        Function::Classifications => {
            fields.cases = Some(scored.cases.iter().map(case_record).collect());
        }
        Function::Accuracy => {
            let measured = scored.accuracy();
            fields.accuracy = Some(AccuracyRecord {
                exact_matches: measured.exact_matches,
                passed: measured.passed,
                total: measured.total,
                acceptable_only: measured.acceptable_only,
            });
        }
        Function::Report => {
            fields.report = Some(ReportOutput {
                passed: scored.passed,
                total: scored.total,
                failures: scored.failures.iter().map(failure_output).collect(),
            });
        }
        Function::Classify | Function::Presets | Function::Preset | Function::FuseCatalog => {}
    }
    Ok(())
}

fn required<'value>(value: Option<&'value str>, name: &str) -> Result<&'value str, OperationError> {
    let Some(found) = value else {
        return Err(OperationError::InvalidRequest {
            message: format!("{name} is required for this function"),
        });
    };
    Ok(found)
}

fn classification(
    prompt: &str,
    system_prompt: Option<&str>,
) -> Result<ClassificationOutput, OperationError> {
    let outcome =
        classify(prompt, system_prompt).map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let score = outcome.score;
    Ok(ClassificationOutput {
        tier: outcome.tier.name().to_owned(),
        score: format!("{score:.6}"),
        signals: outcome.signals,
    })
}

fn case_record(outcome: &CaseOutcome) -> CaseRecord {
    let score = outcome.score;
    CaseRecord {
        case: outcome.case,
        description: outcome.description.clone(),
        prompt: outcome.prompt.clone(),
        expected: outcome.expected.name().to_owned(),
        actual: outcome.actual.name().to_owned(),
        score: format!("{score:.6}"),
        signals: outcome.signals.clone(),
        acceptable: outcome.acceptable.clone(),
        exact: outcome.exact,
        acceptable_pass: outcome.acceptable_pass,
    }
}

fn failure_output(failure: &FailureRecord) -> FailureOutput {
    let score = failure.score;
    FailureOutput {
        case: failure.case,
        description: failure.description.clone(),
        prompt: failure.prompt.clone(),
        expected: failure.expected.name().to_owned(),
        actual: failure.actual.name().to_owned(),
        score: format!("{score:.3}"),
        signals: failure.signals.clone(),
        acceptable: failure.acceptable.clone(),
    }
}
