mod apply;
mod convert;
mod prepare;

use std::mem;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_prompts::registry::prompt_registry_helpers::parse_prompt_version;

use self::apply::apply_compiled;
use self::convert::{to_decision, wire};
use self::prepare::{PreparedPrompt, prepare_request, prompt_id_field};
use crate::guardrails::callback_caps::errors::ProxyHookError;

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
    fn resolve_prompt_spec(
        &self,
        prompt_id: &str,
        version: Option<i64>,
        environment: Option<&str>,
    ) -> Option<PromptSpec>;

    fn prompt_callback(&self, spec: &PromptSpec) -> Option<PromptManagementClient>;

    async fn compile(
        &self,
        request: PromptCompile<'_>,
    ) -> Result<ChatCompletionPrompt, ProxyHookError>;
}

pub struct PromptCompile<'request> {
    pub logging: &'request mut LoggingState,
    pub spec: &'request PromptSpec,
    pub callback: &'request PromptManagementClient,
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

// LiteLLM's ProxyLogging._process_prompt_template
pub async fn process_prompt_template(
    data: &mut JsonMap,
    logging: &mut LoggingState,
    call_type: CallType,
    templates: &dyn PromptTemplates,
) -> Result<(), ProxyHookError> {
    let Some(requested_id) = prompt_id_field(data)? else {
        return Ok(());
    };
    let raw_version = data.get(PROMPT_VERSION).map(to_decision);
    let version = parse_prompt_version(raw_version.as_ref());
    let environment = data.get(PROMPT_ENVIRONMENT).and_then(JsonValue::as_str);
    let spec = templates.resolve_prompt_spec(&requested_id, version, environment);
    let resolved_callback = spec
        .as_ref()
        .and_then(|resolved| templates.prompt_callback(resolved));
    if spec.is_some() {
        data.remove(PROMPT_ID);
        data.remove(PROMPT_ENVIRONMENT);
    }
    let (Some(resolved_spec), Some(prompt_client)) = (spec, resolved_callback) else {
        return Ok(());
    };
    let mut prepared = prepare_request(data, call_type)?;
    let compiled = run_compile(
        templates,
        logging,
        &resolved_spec,
        &prompt_client,
        &mut prepared,
    )
    .await?;
    for (name, value) in &prepared.request_kwargs {
        data.insert(name.clone(), wire(value)?);
    }
    let merge = prepared
        .original
        .as_ref()
        .map(|original| (original, prepared.client.as_slice()));
    apply_compiled(data, merge, compiled)
}

async fn run_compile(
    templates: &dyn PromptTemplates,
    logging: &mut LoggingState,
    spec: &PromptSpec,
    callback: &PromptManagementClient,
    prepared: &mut PreparedPrompt,
) -> Result<ChatCompletionPrompt, ProxyHookError> {
    let request = PromptCompile {
        logging,
        spec,
        callback,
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
