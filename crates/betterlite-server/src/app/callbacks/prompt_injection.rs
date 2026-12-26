mod judge;
mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::prompt_injection::error::PromptInjectionError;
use betterlite_guardrails::prompt_injection::hook::{
    HookCallType as DetectorCallType, PreCallOutcome, PromptInjectionDetection,
};
use betterlite_guardrails::prompt_injection::pool::HeuristicsPool;
use betterlite_models::billing_text::FormattedPromptData;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::http_detail;

use self::judge::CallJudge;
use crate::api::anthropic_messages_routes::errors::blocked::decision_json;
use crate::app::inference::router_completion::{RouterPortError, router_completion};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::routes::chat::call_hooks::failure::exception;
use crate::state::ServerState;

pub const CLASS_NAME: &str = "_OPTIONAL_PromptInjectionDetection";

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    // update_environment's own text: no model list, or llm_api_name is not one of its model names
    #[error(transparent)]
    Environment(PromptInjectionError),
    #[error("the router completion for the detect_prompt_injection judge cannot be built")]
    Router(#[source] RouterPortError),
}

// the detect_prompt_injection arm of initialize_callbacks_on_proxy, with the router update_environment hands it
pub struct InjectionCallback {
    detector: PromptInjectionDetection,
    // built only when llm_api_check is on, so a heuristics-only config starts without a model_list
    judge: Option<RouterCompletion>,
}

pub fn build(state: &Arc<ServerState>) -> Result<Arc<InjectionCallback>, BuildError> {
    let settings = &state.config.sections.prompt_injection;
    // one bounded pool per built callback, and hooks::configured hands that one Arc to every position of the name
    let pool = HeuristicsPool::new(settings.heuristics_max_threads, settings.heuristics_timeout);
    let mut detector =
        PromptInjectionDetection::new(settings.params.clone(), settings.similarity_threshold, pool);
    // _attach_router_to_prompt_injection_detectors: the router's model names, None like B8373's step when there are none
    let model_names = state
        .shared
        .router
        .get()
        .map(|router| {
            router
                .catalog_snapshot()
                .model_names
                .iter()
                .cloned()
                .collect::<Vec<String>>()
        })
        .filter(|names| !names.is_empty());
    detector
        .update_environment(model_names.as_deref())
        .map_err(BuildError::Environment)?;
    let llm_api_check = settings
        .params
        .as_ref()
        .is_some_and(|params| params.llm_api_check);
    let judge = llm_api_check
        .then(|| router_completion(state).map(|assembled| assembled.completion))
        .transpose()
        .map_err(BuildError::Router)?;
    Ok(Arc::new(InjectionCallback { detector, judge }))
}

#[async_trait]
impl ProxyCallback for InjectionCallback {
    // the class defines async_pre_call_hook and async_moderation_hook only
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.request.moderation = true;
        hooks
    }

    fn class_name(&self) -> &str {
        CLASS_NAME
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        PromptInjectionDetection::ENFORCES_REQUEST_CONTENT
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let fields = PromptFields::read(data);
        let checked = self
            .detector
            .pre_call(detector_call_type(call_type), &fields.request())
            .await;
        match checked {
            Ok(PreCallOutcome::Pass) => Ok(PreCallReturn::Unchanged),
            // the reject_as_response string, which process_pre_call_response answers as a chat reply
            Ok(PreCallOutcome::RejectedAsMessage(message)) => Ok(PreCallReturn::Text(message)),
            Err(error) => Err(detector_error(&error)),
        }
    }

    async fn moderation(
        &self,
        data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        call_type: HookCallType,
    ) -> Result<(), ProxyHookError> {
        let fields = PromptFields::read(data);
        let judge = CallJudge {
            router: self.judge.as_ref(),
            failure: Mutex::new(None),
        };
        let checked = self
            .detector
            .moderation(&judge, detector_call_type(call_type), &fields.request())
            .await;
        let Err(error) = checked else {
            return Ok(());
        };
        let failure = judge
            .failure
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        // the judge's router exception reaches _handle_llm_api_exception as raised: its status, the type that status stands for and its text
        Err(failure.map_or_else(
            || detector_error(&error),
            |router| {
                let metadata = router.class.metadata();
                let mut raised = exception(router.to_string(), metadata.status_code);
                raised.headers = metadata.allowed_response_headers;
                ProxyHookError::Proxy(Box::new(raised))
            },
        ))
    }
}

// the request fields get_formatted_prompt reads, as the detector's Json
struct PromptFields {
    messages: Option<Vec<Json>>,
    prompt: Option<Json>,
    input: Option<Json>,
}

impl PromptFields {
    // walked value by value, so the hook body is never written out and parsed again
    fn read(data: &JsonMap) -> Self {
        Self {
            messages: data
                .get("messages")
                .and_then(JsonValue::as_array)
                .map(|messages| messages.iter().map(decision_json).collect()),
            prompt: data.get("prompt").map(decision_json),
            input: data.get("input").map(decision_json),
        }
    }

    fn request(&self) -> FormattedPromptData<'_> {
        FormattedPromptData {
            messages: self.messages.as_deref(),
            prompt: self.prompt.as_ref(),
            input: self.input.as_ref(),
        }
    }
}

// the call type names async_pre_call_hook accepts; any other name skips the scan
fn detector_call_type(call_type: HookCallType) -> DetectorCallType {
    match call_type.name() {
        "acompletion" => DetectorCallType::Acompletion,
        "completion" => DetectorCallType::Completion,
        "text_completion" => DetectorCallType::TextCompletion,
        "embeddings" => DetectorCallType::Embeddings,
        "image_generation" => DetectorCallType::ImageGeneration,
        "moderation" => DetectorCallType::Moderation,
        "audio_transcription" => DetectorCallType::AudioTranscription,
        _ => DetectorCallType::Unsupported,
    }
}

// a rejection is LiteLLM's HTTPException(400) with the error dict; any other failure leaves the hook as itself
fn detector_error(error: &PromptInjectionError) -> ProxyHookError {
    error.rejection().map_or_else(
        || ProxyHookError::Other(error.to_string()),
        |rejection| http_detail(rejection.status.as_u16(), &rejection.detail),
    )
}
