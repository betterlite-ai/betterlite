use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use super::super::messages_native_execute::entry::MessagesEntryResult;
use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_execute::seams::{
    ADVISOR_TOOL_TYPE, InterceptorRequest, MessagesInterceptor, advisor_requested,
};
use super::context::{
    AdvisorToolUse, build_advisor_context, extract_response_text, find_advisor_tool_use,
    inject_advisor_turn, strip_prior_advisor_blocks,
};
use super::credentials::{self, AdvisorCredentials, AdvisorUrlValidation};
use super::error::raised;
use super::settings::AdvisorSettings;
use super::sub_call::{AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls};
use super::tool::{ADVISOR_MAX_USES, AdvisorTool, executor_tools};
use super::wire::{forwarded, max_uses_message, metadata_base, sub_call_metadata};
use super::{MessagesAdvisorInput, MessagesAdvisorResult};

// advisor.py's AdvisorOrchestrationHandler: the tool loop for providers without advisor support.
pub struct AdvisorOrchestrationHandler {
    settings: AdvisorSettings,
    transports: Arc<dyn AdvisorSubCalls>,
    ids: AdvisorRequestIds,
    url_validation: Arc<dyn AdvisorUrlValidation>,
}

// Everything the loop reads after the tool, credentials and request id are settled.
struct Prepared {
    advisor_model: String,
    max_uses: i64,
    credentials: AdvisorCredentials,
    tools: Vec<Json>,
    messages: Vec<Json>,
    metadata_base: IndexMap<String, Json>,
    parent_request_id: String,
    forwarded: IndexMap<String, Json>,
    no_extras: IndexMap<String, Json>,
    routed: bool,
}

impl AdvisorOrchestrationHandler {
    #[must_use]
    pub fn new(
        settings: AdvisorSettings,
        transports: Arc<dyn AdvisorSubCalls>,
        ids: AdvisorRequestIds,
        url_validation: Arc<dyn AdvisorUrlValidation>,
    ) -> Self {
        Self {
            settings,
            transports,
            ids,
            url_validation,
        }
    }

    // handle's body over the already typed request.
    pub async fn orchestrate(
        &self,
        input: &MessagesAdvisorInput<'_>,
    ) -> Result<MessagesAdvisorResult, MessagesExecuteError> {
        let prepared = self.prepare(input).await?;
        self.run_loop(input, &prepared).await
    }

    async fn prepare(
        &self,
        input: &MessagesAdvisorInput<'_>,
    ) -> Result<Prepared, MessagesExecuteError> {
        let tool = AdvisorTool::find(input.tools).ok_or_else(no_advisor_tool)?;
        let advisor_model = tool.model()?;
        let max_uses = tool.max_uses()?.unwrap_or(ADVISOR_MAX_USES);
        let credentials =
            credentials::resolve(&tool, &self.settings, self.url_validation.as_ref()).await?;
        let routed = !credentials.supplied() && self.transports.serves(&advisor_model);
        Ok(Prepared {
            tools: executor_tools(input.tools.unwrap_or(&[])),
            messages: strip_prior_advisor_blocks(input.messages)?,
            metadata_base: metadata_base(input.metadata)?,
            forwarded: forwarded(input.kwargs),
            parent_request_id: self.parent_request_id(input.kwargs)?,
            credentials,
            routed,
            max_uses,
            advisor_model,
            no_extras: IndexMap::new(),
        })
    }

    async fn run_loop(
        &self,
        input: &MessagesAdvisorInput<'_>,
        prepared: &Prepared,
    ) -> Result<MessagesAdvisorResult, MessagesExecuteError> {
        let mut current_messages = prepared.messages.clone();
        let mut iteration: i64 = 0;
        loop {
            let response = self
                .executor_call(input, prepared, &current_messages)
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
        input: &MessagesAdvisorInput<'_>,
        prepared: &Prepared,
        messages: &[Json],
        executor_response: &Json,
        block: &AdvisorToolUse,
    ) -> Result<Vec<Json>, MessagesExecuteError> {
        let advisor_messages = build_advisor_context(messages, executor_response, block)?;
        let advisor_response = self
            .advisor_call(input, prepared, &advisor_messages)
            .await?;
        let advisor_text = extract_response_text(&advisor_response)?;
        Ok(inject_advisor_turn(
            messages,
            executor_response,
            block,
            &advisor_text,
        ))
    }

    async fn executor_call(
        &self,
        input: &MessagesAdvisorInput<'_>,
        prepared: &Prepared,
        messages: &[Json],
    ) -> Result<Json, MessagesExecuteError> {
        let metadata =
            sub_call_metadata(&prepared.metadata_base, false, &prepared.parent_request_id);
        self.transports
            .executor(AdvisorSubCall {
                model: input.model,
                messages,
                tools: Some(&prepared.tools),
                stream: false,
                max_tokens: input.max_tokens,
                custom_llm_provider: input.custom_llm_provider,
                api_key: input.api_key.map(|secret| secret.expose_secret().as_str()),
                api_base: input.api_base,
                metadata,
                stop_sequences: input.stop_sequences,
                system: input.system,
                temperature: input.temperature,
                thinking: input.thinking,
                tool_choice: input.tool_choice,
                top_k: input.top_k,
                top_p: input.top_p,
                kwargs: &prepared.forwarded,
            })
            .await
    }

    async fn advisor_call(
        &self,
        input: &MessagesAdvisorInput<'_>,
        prepared: &Prepared,
        messages: &[Json],
    ) -> Result<Json, MessagesExecuteError> {
        let metadata =
            sub_call_metadata(&prepared.metadata_base, true, &prepared.parent_request_id);
        // The router branch carries neither the tool's api_key nor its api_base.
        let (api_key, api_base) = if prepared.routed {
            (None, None)
        } else {
            (
                prepared
                    .credentials
                    .api_key
                    .as_ref()
                    .map(|secret| secret.expose_secret().as_str()),
                prepared.credentials.api_base.as_deref(),
            )
        };
        let call = AdvisorSubCall {
            model: &prepared.advisor_model,
            messages,
            tools: None,
            stream: false,
            max_tokens: input.max_tokens,
            custom_llm_provider: None,
            api_key,
            api_base,
            metadata,
            stop_sequences: None,
            system: None,
            temperature: None,
            thinking: None,
            tool_choice: None,
            top_k: None,
            top_p: None,
            kwargs: &prepared.no_extras,
        };
        if prepared.routed {
            self.transports.routed(call).await
        } else {
            self.transports.direct(call).await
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

fn final_result(stream: bool, response: Json) -> MessagesAdvisorResult {
    if stream {
        MessagesAdvisorResult::Stream(response)
    } else {
        MessagesAdvisorResult::Response(response)
    }
}

// handle() called but no advisor_20260301 tool found in tools list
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
        let input = MessagesAdvisorInput::from(request);
        self.orchestrate(&input).await?.into_entry()
    }
}
