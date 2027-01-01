mod apply;
mod convert;
mod prepare;

use std::mem;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_provider_selection::prompting::PromptManagerError;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_prompts::registry::prompt_registry::Registration;
use betterlite_prompts::registry::prompt_registry_helpers::parse_prompt_version;

use self::apply::apply_compiled;
use self::convert::{as_json, wire};
use self::prepare::{PreparedPrompt, prepare_request, text_of};
use super::walk::PreCallWalk;
use super::walk::ports::PreCallMode;
use super::{PreCallHook, record_evaluations};
use crate::guardrails::callback_caps::errors::{PreCallHookError, ProxyHookError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use betterlite_core::routes::CallType;
use std::sync::Arc;

pub(super) const PROMPT_ID: &str = "prompt_id";
const PROMPT_ENVIRONMENT: &str = "prompt_environment";
const PROMPT_VARIABLES: &str = "prompt_variables";
const PROMPT_LABEL: &str = "prompt_label";
const PROMPT_VERSION: &str = "prompt_version";
const PROMPT_KEYS: [&str; 5] = [
    PROMPT_ID,
    PROMPT_ENVIRONMENT,
    PROMPT_LABEL,
    PROMPT_VARIABLES,
    PROMPT_VERSION,
];
const MODEL: &str = "model";
const MESSAGES: &str = "messages";
const INPUT: &str = "input";

// B4058's registry and compile call, behind the interface B8399 builds over them
#[async_trait]
pub trait PromptTemplates: Send + Sync {
    async fn resolve_prompt(
        &self,
        prompt_id: &str,
        version: Option<i64>,
        environment: Option<&str>,
    ) -> Option<ResolvedPrompt>;

    async fn compile(
        &self,
        request: PromptCompile<'_>,
    ) -> Result<ChatCompletionPrompt, PromptManagerError>;
}

pub struct ResolvedPrompt {
    pub spec: PromptSpec,
    pub registration: Option<Registration>,
}

pub struct PromptCompile<'request> {
    pub logging: &'request mut LoggingState,
    pub spec: &'request PromptSpec,
    pub registration: &'request Registration,
    pub prompt_id: Option<&'request str>,
    pub model: &'request str,
    pub messages: Vec<Json>,
    pub non_default_params: JsonObject,
    pub prompt_variables: Option<&'request JsonObject>,
    pub prompt_label: Option<&'request str>,
    pub prompt_version: Option<i64>,
    // the compile records the gateway injection marker here, the way LiteLLM stamps the live request dict
    pub request_kwargs: &'request mut JsonObject,
}

impl PreCallWalk<'_> {
    // The proxy classifies prompt failures after the walk, so retain their typed source.
    pub async fn run_logged(
        &self,
        callbacks: &[Arc<dyn ProxyCallback>],
        mut data: JsonMap,
        logging: &mut LoggingState,
    ) -> Result<Option<JsonMap>, PreCallHookError> {
        if !matches!(self.mode, PreCallMode::GuardrailsOnly) {
            self.hook
                .alerts
                .start_hanging_request_check(Some(data.clone()));
        }
        let prepared = self
            .hook
            .prepare_prompt(&mut data, logging, self.call_type, self.mode)
            .await;
        if let Err(error) = prepared {
            record_evaluations(&data);
            return Err(error);
        }
        let outcome = self.walk(callbacks, &mut data, None).await;
        record_evaluations(&data);
        self.hook
            .finish(outcome, data, self.user_api_key_dict)
            .await
            .map_err(PreCallHookError::from)
    }
}

impl PreCallHook {
    async fn prepare_prompt(
        &self,
        data: &mut JsonMap,
        logging: &mut LoggingState,
        call_type: HookCallType,
        mode: PreCallMode,
    ) -> Result<(), PreCallHookError> {
        if matches!(mode, PreCallMode::GuardrailsOnly)
            || !matches!(
                call_type,
                HookCallType::Known(
                    CallType::Completion | CallType::Acompletion | CallType::Aresponses
                )
            )
            || data.get(PROMPT_ID).is_none_or(JsonValue::is_null)
        {
            return Ok(());
        }
        let Some(templates) = self.prompt_templates() else {
            return Ok(());
        };
        apply_template(data, logging, call_type, templates.as_ref()).await
    }
}

// LiteLLM's ProxyLogging._process_prompt_template
pub async fn process_prompt_template(
    data: &mut JsonMap,
    logging: &mut LoggingState,
    call_type: HookCallType,
    templates: &dyn PromptTemplates,
) -> Result<(), ProxyHookError> {
    apply_template(data, logging, call_type, templates)
        .await
        .map_err(ProxyHookError::from)
}

async fn apply_template(
    data: &mut JsonMap,
    logging: &mut LoggingState,
    call_type: HookCallType,
    templates: &dyn PromptTemplates,
) -> Result<(), PreCallHookError> {
    let Some(requested_id) = text_of(data.get(PROMPT_ID), "prompt_id must be a string")? else {
        return Ok(());
    };
    let raw_version: Option<Json> = data.get(PROMPT_VERSION).map(as_json).transpose()?;
    let version = parse_prompt_version(raw_version.as_ref());
    let environment = data.get(PROMPT_ENVIRONMENT).and_then(JsonValue::as_str);
    let Some(resolved) = templates
        .resolve_prompt(&requested_id, version, environment)
        .await
    else {
        return Ok(());
    };
    data.remove(PROMPT_ID);
    data.remove(PROMPT_ENVIRONMENT);
    let Some(registration) = resolved.registration else {
        return Ok(());
    };
    let mut prepared = prepare_request(data, call_type)?;
    let compiled = run_compile(
        templates,
        logging,
        &resolved.spec,
        &registration,
        &mut prepared,
    )
    .await?;
    for (name, value) in &prepared.request_kwargs {
        data.insert(name.clone(), wire(value)?);
    }
    apply_compiled(data, &prepared, compiled).map_err(PreCallHookError::from)
}

async fn run_compile(
    templates: &dyn PromptTemplates,
    logging: &mut LoggingState,
    spec: &PromptSpec,
    registration: &Registration,
    prepared: &mut PreparedPrompt,
) -> Result<ChatCompletionPrompt, PromptManagerError> {
    let request = PromptCompile {
        logging,
        spec,
        registration,
        prompt_id: spec.litellm_params.prompt_id.as_deref(),
        model: &prepared.model,
        messages: mem::take(&mut prepared.messages),
        non_default_params: mem::take(&mut prepared.non_default_params),
        prompt_variables: prepared.variables.as_ref(),
        prompt_label: prepared.label.as_deref(),
        prompt_version: prepared.version,
        request_kwargs: &mut prepared.request_kwargs,
    };
    templates.compile(request).await
}
