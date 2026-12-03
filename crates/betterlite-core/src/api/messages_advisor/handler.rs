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

// Which side of the loop a sub-call serves.
#[derive(Clone, Copy)]
enum AdvisorSide {
    Executor,
    Advisor,
}

// The arguments that differ between the executor and advisor turns of one sub-call.
struct SideCall<'call> {
    model: &'call str,
    tools: Option<&'call [Json]>,
    provider: Option<&'call str>,
    api_key: Option<&'call str>,
    api_base: Option<&'call str>,
    kwargs: &'call IndexMap<String, Json>,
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
        input: &MessagesAdvisorInput<'_>,
        prepared: &Prepared,
        messages: &[Json],
        executor_response: &Json,
        block: &AdvisorToolUse,
    ) -> Result<Vec<Json>, MessagesExecuteError> {
        let advisor_messages = build_advisor_context(messages, executor_response, block)?;
        let advisor_response = self
            .sub_call(input, prepared, &advisor_messages, AdvisorSide::Advisor)
            .await?;
        let advisor_text = extract_response_text(&advisor_response)?;
        Ok(inject_advisor_turn(
            messages,
            executor_response,
            block,
            &advisor_text,
        ))
    }

    // One litellm.messages.anthropic_messages call for either side of the loop.
    async fn sub_call(
        &self,
        input: &MessagesAdvisorInput<'_>,
        prepared: &Prepared,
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
            stop_sequences: input.stop_sequences,
            system: input.system,
            temperature: input.temperature,
            thinking: input.thinking,
            tool_choice: input.tool_choice,
            top_k: input.top_k,
            top_p: input.top_p,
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

// The router branch carries neither the tool's api_key nor its api_base.
fn advisor_credentials(prepared: &Prepared) -> (Option<&str>, Option<&str>) {
    if prepared.routed {
        return (None, None);
    }
    (
        prepared
            .credentials
            .api_key
            .as_ref()
            .map(|secret| secret.expose_secret().as_str()),
        prepared.credentials.api_base.as_deref(),
    )
}

fn side_call<'call>(
    input: &'call MessagesAdvisorInput<'_>,
    prepared: &'call Prepared,
    side: AdvisorSide,
) -> SideCall<'call> {
    match side {
        AdvisorSide::Executor => SideCall {
            model: input.model,
            tools: Some(prepared.tools.as_slice()),
            provider: input.custom_llm_provider,
            api_key: input.api_key.map(|secret| secret.expose_secret().as_str()),
            api_base: input.api_base,
            kwargs: &prepared.forwarded,
        },
        AdvisorSide::Advisor => {
            let (api_key, api_base) = advisor_credentials(prepared);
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
        let prepared = self.prepare(&input).await?;
        self.run_loop(&input, &prepared).await?.into_entry()
    }
}
