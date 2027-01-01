use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, JsonMap, get_text};
use betterlite_websearch::anthropic_followup::patch::FollowupLogging;
use betterlite_websearch::anthropic_followup::plan::{AnthropicFollowup, AnthropicPlanRequest};
use betterlite_websearch::call_transformation::WebSearchTransformation;
use betterlite_websearch::call_transformation::wire::Response;
use betterlite_websearch::loop_eligibility::{ToolsDict, WebSearchInterceptionState};
use betterlite_websearch::native_blocks::{ResponseJson, post_agentic_response_hook};
use betterlite_websearch::tools::Tool;
use serde_json::value::{RawValue, to_raw_value};

use super::error::CallbackError;
use super::{CALLBACK_NAME, WebSearchCallback};

const SURFACE_KEY: &str = "_agentic_loop_api_surface";
const LOOP_PARAMS_KEY: &str = "agentic_loop_params";
const WEBSEARCH_TOOL_TYPE: &str = "websearch";

#[async_trait]
impl AgenticCallback for WebSearchCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    // the class also overrides async_run_agentic_loop, but every loop prefers the plan path, so run_loop stays false
    fn overrides(&self) -> AgenticOverrides {
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: true,
            post_response: true,
            cleanup: false,
        }
    }

    async fn should_run_agentic_loop(
        &self,
        call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        loop_gate(&self.gate, call).map_err(AgenticHookError::from)
    }

    async fn build_agentic_loop_plan(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        loop_plan(&self.followup, call)
            .await
            .map_err(AgenticHookError::from)
    }

    async fn post_agentic_loop_response(
        &self,
        response: Box<RawValue>,
        plan: &AgenticLoopPlan,
        _kwargs: &JsonMap,
    ) -> Result<Box<RawValue>, AgenticHookError> {
        let injected = serde_json::from_str(response.get()).and_then(|parsed| {
            let encoded = serde_json::to_string(&plan.metadata)?;
            let metadata: BTreeMap<String, ResponseJson> = serde_json::from_str(&encoded)?;
            to_raw_value(&post_agentic_response_hook(parsed, &metadata))
        });
        injected.map_err(|error| AgenticHookError::from(CallbackError::from(error)))
    }
}

fn loop_gate(
    gate: &WebSearchInterceptionState,
    call: &AgenticCall<'_>,
) -> Result<AgenticGate, CallbackError> {
    let tools: Option<Vec<Tool>> = call
        .tools
        .map(|listed| serde_json::to_value(listed).and_then(serde_json::from_value))
        .transpose()?;
    let surface = get_text(call.kwargs, SURFACE_KEY);
    // the gate never reads the request messages, as LiteLLM's does not
    let detected = gate.async_should_run_agentic_loop(
        call.response.get(),
        call.model,
        &[],
        tools.as_deref(),
        call.stream,
        call.custom_llm_provider,
        surface.as_deref(),
    )?;
    let Some(found) = detected else {
        return Ok(AgenticGate::default());
    };
    let encoded = serde_json::to_string(&found)?;
    Ok(AgenticGate {
        run: true,
        tools: serde_json::from_str(&encoded)?,
    })
}

async fn loop_plan(
    followup: &AnthropicFollowup,
    call: &AgenticLoopCall<'_>,
) -> Result<AgenticLoopPlan, CallbackError> {
    let tools = tools_dict(call)?;
    let mut model_call_details = JsonMap::new();
    if let Some(params) = call
        .logging
        .and_then(|logged| logged.agentic_loop_params.as_ref())
    {
        model_call_details.insert(LOOP_PARAMS_KEY.to_owned(), to_raw_value(params)?);
    }
    let logging = call.logging.map(|logged| FollowupLogging {
        call_id: logged.call_id.as_deref(),
        model_call_details: &model_call_details,
    });
    let request = AnthropicPlanRequest {
        model: call.model,
        messages: call.messages,
        optional_params: call.optional_params,
        logging: logging.as_ref(),
        kwargs: call.kwargs,
    };
    followup
        .build_agentic_loop_plan(&tools, &request)
        .await
        .map_err(CallbackError::from)
}

// Call has no Deserialize, so the plan detects the same calls again in the response the gate read
fn tools_dict(call: &AgenticLoopCall<'_>) -> Result<ToolsDict, CallbackError> {
    let response_format = match get_text(call.tools, "response_format").as_deref() {
        Some("openai") => "openai",
        Some("responses") => "responses",
        Some(_) | None => "anthropic",
    };
    let response: Response = serde_json::from_str(call.response.get())?;
    let (_, tool_calls) =
        WebSearchTransformation::transform_request(&response, call.stream, response_format)?;
    let thinking_blocks: Option<Vec<ResponseJson>> = call
        .tools
        .get("thinking_blocks")
        .map(|raw| serde_json::from_str(raw.get()))
        .transpose()?;
    Ok(ToolsDict {
        tool_calls,
        tool_type: WEBSEARCH_TOOL_TYPE,
        provider: get_text(call.tools, "provider").unwrap_or_default(),
        response_format,
        thinking_blocks,
    })
}
