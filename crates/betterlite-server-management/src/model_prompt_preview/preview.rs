use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_router::classifier_verdict::error::ClassifierVerdictError;
use betterlite_router::classifier_verdict::prompt::{
    built_in_tier_prompt, classification_system_prompt, custom_tier_prompt,
};
use betterlite_router::classifier_verdict::rubric::ClassificationRubric;
use betterlite_router::tier_definitions::model::TierDefinition;
use serde::Serialize;

use crate::model_prompt_preview::labels::{LabelError, TierLabels};
use crate::model_prompt_preview::request::PreviewRequest;

pub const CONTEXT_WINDOW_SIZE_PARAM: &str = "context_window_size";
pub const TIER_LABELS_PARAM: &str = "tier_labels";

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("context_window_size must be non-negative")]
    NegativeContextWindow,
    #[error(transparent)]
    Labels(#[from] LabelError),
    #[error(transparent)]
    Prompt(#[from] ClassifierVerdictError),
}

// the four fields LiteLLM's ProxyException carries into the error body
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreviewErrorResponse {
    pub status: u16,
    pub error_type: ProxyErrorTypes,
    pub param: Option<String>,
    pub code: String,
}

impl PreviewError {
    #[must_use]
    pub fn response(&self) -> PreviewErrorResponse {
        match self {
            Self::NegativeContextWindow => PreviewErrorResponse {
                status: 400,
                error_type: ProxyErrorTypes::BadRequestError,
                param: Some(CONTEXT_WINDOW_SIZE_PARAM.to_owned()),
                code: "400".to_owned(),
            },
            Self::Labels(_) => PreviewErrorResponse {
                status: 400,
                error_type: ProxyErrorTypes::BadRequestError,
                param: Some(TIER_LABELS_PARAM.to_owned()),
                code: "400".to_owned(),
            },
            Self::Prompt(_) => PreviewErrorResponse {
                status: 500,
                error_type: ProxyErrorTypes::InternalServerError,
                param: None,
                code: "500".to_owned(),
            },
        }
    }
}

pub struct DefaultPromptQuery<'query> {
    pub context_window_size: i64,
    pub tier_labels: Option<&'query str>,
    pub classification_rubric: Option<ClassificationRubric>,
}

// get_auto_router_classifier_default_prompt: the window's sign is judged before the labels parse, and an empty query keeps the built-in ladder
pub fn default_prompt(query: &DefaultPromptQuery<'_>) -> Result<String, PreviewError> {
    let window = u64::try_from(query.context_window_size)
        .map_err(|_negative| PreviewError::NegativeContextWindow)?;
    let labels = match query.tier_labels {
        Some(text) if !text.is_empty() => TierLabels::from_query_json(text.as_bytes())?,
        Some(_) | None => TierLabels::from_map(BTreeMap::new())?,
    };
    Ok(classification_system_prompt(
        window,
        None,
        &labels.0.labeled_tiers(),
        query.classification_rubric,
    )?)
}

// preview_auto_router_classifier_prompt: labels are validated for either tier set, and a present tier_definitions list replaces the built-in rubric
pub fn preview(request: &PreviewRequest) -> Result<String, PreviewError> {
    let window = u64::try_from(request.context_window_size.0)
        .map_err(|_negative| PreviewError::NegativeContextWindow)?;
    let labels = match &request.tier_labels {
        Some(requested) => TierLabels::from_known(requested.0.clone())?,
        None => TierLabels::from_map(BTreeMap::new())?,
    };
    let prompt = request
        .classification_prompt
        .as_ref()
        .map(|text| text.0.as_str());
    let examples = request
        .classification_examples
        .as_ref()
        .map(|text| text.0.as_str());
    let Some(definitions) = request.tier_definitions.as_ref() else {
        return Ok(built_in_tier_prompt(
            prompt,
            window,
            &labels.0.labeled_tiers(),
            request.classification_rubric,
            examples,
        )?);
    };
    let rendered: Vec<TierDefinition> = definitions
        .iter()
        .map(|normalized| normalized.definition.clone())
        .collect();
    Ok(custom_tier_prompt(&rendered, prompt, window, examples)?)
}
