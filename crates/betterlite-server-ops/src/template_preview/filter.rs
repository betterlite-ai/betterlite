use async_trait::async_trait;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_guardrails::{
    content_filter_guard::ContentFilterGuardrail,
    content_filter_init::args::ContentFilterArgs,
    content_filter_inputs::images::{
        ImageDescriptionCompletion, ImageDescriptionRequest, ImageDescriptionResponse,
    },
    generic_guardrail_contracts::GuardrailInputType,
    guardrail_base::{contract::GuardrailContract as _, inputs::GuardrailApiInputs},
    guardrail_registry::rows::GuardrailRows,
};
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use std::{collections::BTreeMap, convert::Infallible};
use tokio::task::JoinSet;

use super::{
    error::{FilterError, RunFailure},
    run::{ContentFilterParams, ContentFilterRunner},
};

// The temporary class has no image router and never consults registered guardrails.
enum TextOnly {}

#[async_trait]
impl ImageDescriptionCompletion for TextOnly {
    type Error = Infallible;
    async fn describe(
        &self,
        _request: &ImageDescriptionRequest,
    ) -> Result<ImageDescriptionResponse, Self::Error> {
        match *self {}
    }
}

impl<Rows: GuardrailRows + 'static> ContentFilterRunner for GuardrailClasses<Rows> {
    async fn run(
        &self,
        params: &ContentFilterParams,
        text: &str,
    ) -> Result<Vec<String>, RunFailure> {
        run_filter(params, text).await
    }
}

fn build(params: ContentFilterParams) -> Result<ContentFilterGuardrail<TextOnly>, FilterError> {
    let args = ContentFilterArgs {
        name: params.guardrail_name,
        guardrail_id: None,
        policy_template: None,
        patterns: params.patterns.map(serde_json::from_value).transpose()?,
        blocked_words: params
            .blocked_words
            .map(serde_json::from_value)
            .transpose()?,
        blocked_words_file: None,
        event_hook: LitellmParamsMode::One("pre_call".to_owned()),
        default_on: params.default_on,
        categories: params.categories.map(serde_json::from_value).transpose()?,
        severity_threshold: "medium".to_owned(),
        router_present: false,
        image_model: None,
        competitor_intent_config: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
    };
    let mut filter = ContentFilterGuardrail::new(args, None)?;
    if let Some(format) = params.pattern_redaction_format {
        filter.pattern_redaction_format = format;
    }
    Ok(filter)
}

pub(super) async fn run_filter(
    params: &ContentFilterParams,
    text: &str,
) -> Result<Vec<String>, RunFailure> {
    // Compiling patterns and reading the category catalog can block a server worker.
    let mut builds = JoinSet::new();
    let config = params.clone();
    builds.spawn_blocking(move || build(config));
    let filter = builds
        .join_next()
        .await
        .ok_or(FilterError::Cancelled)?
        .map_err(FilterError::Join)??;
    let inputs = GuardrailApiInputs {
        texts: Some(vec![text.to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    };
    let output = filter
        .apply_guardrail(
            inputs,
            &mut BTreeMap::new(),
            GuardrailInputType::Request,
            None,
        )
        .await?;
    Ok(output.texts.unwrap_or_default())
}
