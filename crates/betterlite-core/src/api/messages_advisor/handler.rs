use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::super::messages_native_execute::entry::MessagesEntryResult;
use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_execute::seams::{
    ADVISOR_TOOL_TYPE, InterceptorRequest, MessagesInterceptor, advisor_requested,
};
use super::context::{
    AdvisorToolUse, build_advisor_context, extract_response_text, find_advisor_tool_use,
    inject_advisor_turn, strip_prior_advisor_blocks,
};
use super::credentials::{self, AdvisorUrlValidation};
use super::error::raised;
use super::settings::AdvisorSettings;
use super::sub_call::{AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls};
use super::tool::{ADVISOR_MAX_USES, advisor_config, advisor_model, executor_tools};
use super::wire::{forwarded, max_uses_message, metadata_base, owned, sub_call_metadata};
use super::{MessagesAdvisorInput, MessagesAdvisorResult};

// advisor.py's AdvisorOrchestrationHandler: the tool loop for providers without advisor support.
pub struct AdvisorOrchestrationHandler {
    pub settings: AdvisorSettings,
    pub transports: Arc<dyn AdvisorSubCalls>,
    pub ids: AdvisorRequestIds,
    pub url_validation: Arc<dyn AdvisorUrlValidation>,
}

#[derive(Clone, Copy)]
enum AdvisorSide {
    Executor,
    Advisor,
}

struct SideCall<'call> {
    model: &'call str,
    tools: Option<&'call [Json]>,
    provider: Option<&'call str>,
    api_key: Option<&'call SecretString>,
    api_base: Option<&'call str>,
    kwargs: &'call IndexMap<String, Json>,
}

impl AdvisorOrchestrationHandler {
    async fn prepare(
        &self,
        input: &InterceptorRequest<'_>,
    ) -> Result<MessagesAdvisorInput, MessagesExecuteError> {
        let config = advisor_config(input.tools)?.ok_or_else(no_advisor_tool)?;
        let model = advisor_model(&config)?;
        let max_uses =
            owned(config.max_uses.as_ref(), "max_uses", "an integer")?.unwrap_or(ADVISOR_MAX_USES);
        let resolved =
            credentials::resolve(&config, &self.settings, self.url_validation.as_ref()).await?;
        let routed = !resolved.supplied() && self.transports.serves(&model);
        let executor_tool_list = executor_tools(input.tools.unwrap_or(&[]));
        let stripped_messages = strip_prior_advisor_blocks(input.messages)?;
        let base_metadata = metadata_base(input.metadata)?;
        let caller_extras = forwarded(input.kwargs);
        let request_id = self.parent_request_id(input.kwargs)?;
        let extras = IndexMap::new();
        Ok(MessagesAdvisorInput {
            advisor_model: model,
            max_uses,
            credentials: resolved,
            routed,
            tools: executor_tool_list,
            messages: stripped_messages,
            metadata_base: base_metadata,
            forwarded: caller_extras,
            parent_request_id: request_id,
            no_extras: extras,
        })
    }

    async fn run_loop(
        &self,
        input: &InterceptorRequest<'_>,
        prepared: &MessagesAdvisorInput,
    ) -> Result<MessagesAdvisorResult, MessagesExecuteError> {
        let mut current_messages = prepared.messages.clone();
        let mut iteration: i64 = 0;
        loop {
            let response = self
                .sub_call(input, prepared, &current_messages, AdvisorSide::Executor)
                .await?;
            let Some(block) = find_advisor_tool_use(&response)? else {
                return Ok(final_result(input.stream, response));
            };
            iteration = iteration.saturating_add(1);
            if iteration > prepared.max_uses {
                return Err(raised(
                    "AdvisorMaxIterationsError",
                    max_uses_message(prepared.max_uses),
                ));
            }
            current_messages = self
                .advisor_turn(input, prepared, &current_messages, &response, &block)
                .await?;
        }
    }

    async fn advisor_turn(
        &self,
        input: &InterceptorRequest<'_>,
        prepared: &MessagesAdvisorInput,
        messages: &[Json],
        executor_response: &Json,
        block: &AdvisorToolUse,
    ) -> Result<Vec<Json>, MessagesExecuteError> {
        let advisor_messages = build_advisor_context(messages, executor_response, block)?;
        let advisor_response = self
            .sub_call(input, prepared, &advisor_messages, AdvisorSide::Advisor)
            .await?;
        let advisor_text = extract_response_text(&advisor_response)?;
        inject_advisor_turn(messages, executor_response, block, &advisor_text)
    }

    // One litellm.messages.anthropic_messages call for either side of the loop.
    async fn sub_call(
        &self,
        input: &InterceptorRequest<'_>,
        prepared: &MessagesAdvisorInput,
        messages: &[Json],
        side: AdvisorSide,
    ) -> Result<Json, MessagesExecuteError> {
        let metadata = match side {
            AdvisorSide::Executor => {
                sub_call_metadata(&prepared.metadata_base, false, &prepared.parent_request_id)
            }
            AdvisorSide::Advisor => {
                sub_call_metadata(&prepared.metadata_base, true, &prepared.parent_request_id)
            }
        };
        let caller = match side {
            AdvisorSide::Executor => Some(input),
            AdvisorSide::Advisor => None,
        };
        let side_data = side_call(input, prepared, side);
        let call = AdvisorSubCall {
            model: side_data.model,
            messages,
            tools: side_data.tools,
            stream: false,
            max_tokens: input.max_tokens,
            custom_llm_provider: side_data.provider,
            api_key: side_data.api_key,
            api_base: side_data.api_base,
            metadata,
            stop_sequences: caller.and_then(|request| request.stop_sequences),
            system: caller.and_then(|request| request.system),
            temperature: caller.and_then(|request| request.temperature),
            thinking: caller.and_then(|request| request.thinking),
            tool_choice: caller.and_then(|request| request.tool_choice),
            top_k: caller.and_then(|request| request.top_k),
            top_p: caller.and_then(|request| request.top_p),
            kwargs: side_data.kwargs,
        };
        match side {
            AdvisorSide::Executor => self.transports.executor(call).await,
            AdvisorSide::Advisor if prepared.routed => self.transports.routed(call).await,
            AdvisorSide::Advisor => self.transports.direct(call).await,
        }
    }

    // kwargs.pop("litellm_call_id", None) or uuid.uuid4()
    fn parent_request_id(
        &self,
        kwargs: &IndexMap<String, Json>,
    ) -> Result<String, MessagesExecuteError> {
        match kwargs.get("litellm_call_id") {
            None | Some(Json::Null) => Ok((self.ids)()),
            Some(Json::Text(value)) => Ok(value.clone()),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                Err(MessagesExecuteError::FieldType {
                    field: "litellm_call_id",
                    expected: "a string",
                })
            }
        }
    }
}

fn side_call<'call>(
    input: &'call InterceptorRequest<'_>,
    prepared: &'call MessagesAdvisorInput,
    side: AdvisorSide,
) -> SideCall<'call> {
    match side {
        AdvisorSide::Executor => SideCall {
            model: input.model,
            tools: Some(prepared.tools.as_slice()),
            provider: input.custom_llm_provider,
            api_key: input.api_key,
            api_base: input.api_base,
            kwargs: &prepared.forwarded,
        },
        AdvisorSide::Advisor => {
            // The router branch carries neither the tool's api_key nor its api_base.
            let credentials = &prepared.credentials;
            let (api_key, api_base) = if prepared.routed {
                (None, None)
            } else {
                (
                    credentials.api_key.as_ref(),
                    credentials.api_base.as_deref(),
                )
            };
            SideCall {
                model: prepared.advisor_model.as_str(),
                tools: None,
                provider: None,
                api_key,
                api_base,
                kwargs: &prepared.no_extras,
            }
        }
    }
}

fn final_result(stream: bool, response: Json) -> MessagesAdvisorResult {
    if stream {
        MessagesAdvisorResult::Stream(response)
    } else {
        MessagesAdvisorResult::Response(response)
    }
}

fn no_advisor_tool() -> MessagesExecuteError {
    raised(
        "ValueError",
        format!("handle() called but no {ADVISOR_TOOL_TYPE} tool found in tools list"),
    )
}

#[async_trait]
impl MessagesInterceptor for AdvisorOrchestrationHandler {
    fn can_handle(&self, tools: Option<&[Json]>, provider: Option<&str>) -> bool {
        advisor_requested(tools, provider)
    }

    async fn handle(
        &self,
        request: &InterceptorRequest<'_>,
    ) -> Result<MessagesEntryResult, MessagesExecuteError> {
        let prepared = self.prepare(request).await?;
        self.run_loop(request, &prepared).await?.into_entry()
    }
}
