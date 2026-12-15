use betterlite_guardrails::content_filter_guard::GUARDRAIL_PROVIDER;
use betterlite_policy::template_catalog::TemplateRecord;
use serde::Serialize;
use std::{borrow::Cow, sync::Arc};

use super::{error::RunFailure, overall::Action, request::Definition};

#[derive(Clone, Debug)]
pub struct ContentFilterParams {
    pub guardrail_name: String,
    pub patterns: Option<TemplateRecord>,
    pub blocked_words: Option<TemplateRecord>,
    pub categories: Option<TemplateRecord>,
    pub pattern_redaction_format: Option<String>,
    pub default_on: bool,
}

pub trait ContentFilterRunner: Send + Sync + 'static {
    fn run(
        &self,
        params: &ContentFilterParams,
        text: &str,
    ) -> impl Future<Output = Result<Vec<String>, RunFailure>> + Send;
}

#[derive(Serialize, Debug)]
pub struct GuardrailTestResultEntry<'text> {
    pub guardrail_name: String,
    pub action: Action,
    pub output_text: Cow<'text, str>,
    pub details: String,
}

pub struct TemplatePreview<Runner>(pub Arc<Runner>);

impl<Runner: ContentFilterRunner> TemplatePreview<Runner> {
    pub async fn preview<'text>(
        &self,
        definitions: Vec<Definition>,
        text: &'text str,
    ) -> Vec<GuardrailTestResultEntry<'text>> {
        let mut results = Vec::with_capacity(definitions.len());
        for definition in definitions {
            let params = definition.litellm_params;
            if params.guardrail != GUARDRAIL_PROVIDER {
                results.push(GuardrailTestResultEntry {
                    guardrail_name: definition.guardrail_name,
                    action: Action::Unsupported,
                    output_text: Cow::Borrowed(text),
                    details: format!(
                        "Preview not available for guardrail type: {}",
                        params.guardrail
                    ),
                });
                continue;
            }
            let filter = ContentFilterParams {
                guardrail_name: definition.guardrail_name,
                patterns: params.patterns,
                blocked_words: params.blocked_words,
                categories: params.categories,
                pattern_redaction_format: params.pattern_redaction_format,
                default_on: params.default_on,
            };
            let outcome = self.0.run(&filter, text).await;
            results.push(entry(filter.guardrail_name, text, outcome));
        }
        results
    }
}

fn entry(
    guardrail_name: String,
    text: &str,
    outcome: Result<Vec<String>, RunFailure>,
) -> GuardrailTestResultEntry<'_> {
    let (action, output_text, details) = match outcome {
        Ok(texts) => match texts.into_iter().next() {
            Some(first) if first != text => (
                Action::Masked,
                Cow::Owned(first),
                "Content was modified (masked)".to_owned(),
            ),
            Some(_) | None => (
                Action::Passed,
                Cow::Borrowed(text),
                "No issues detected".to_owned(),
            ),
        },
        Err(RunFailure::Blocked { detail }) => {
            let reason = detail
                .get("error")
                .and_then(TemplateRecord::as_str)
                .or_else(|| detail.as_str())
                .map_or_else(|| detail.to_string(), str::to_owned);
            (Action::Blocked, Cow::Borrowed(""), reason)
        }
        Err(RunFailure::Failed { message }) => (Action::Error, Cow::Borrowed(text), message),
    };
    GuardrailTestResultEntry {
        guardrail_name,
        action,
        output_text,
        details,
    }
}
