use betterlite_context::agentic_callback::{AgenticCallback, AgenticGate, AgenticLoopCall};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, FollowupMessage};
use betterlite_openai::chat::response::ChatResponse;
use serde_json::from_str;
use serde_json::value::RawValue;

use super::error::ProviderHookError;
use super::followup::{PlanFollowup, execute_plan};
use super::{ProviderChatCall, chat_gate, provider_kwargs, run_and_send};
use crate::api::chat_agentic_loop::entry::parse_tools;
use crate::api::chat_agentic_loop::error::ChatCallError;
use crate::api::chat_agentic_loop::safety::check_loop_safety;
use crate::api::chat_agentic_loop::settings::{AgenticSettings, is_set, read_settings};
use crate::api::chat_agentic_loop::{ChatContinuation, ChatLoopCall, ChatLoopResult};

mod tests;

// BaseLLMHTTPHandler.completion copies this litellm_params flag into model_call_details before the send
const CONVERTED_STREAM_KEY: &str = "_websearch_interception_converted_stream";

pub enum HttpHookOutcome {
    Loop(ChatLoopResult),
    // the caller turns it into one stream chunk with B010's convert_model_response_to_streaming
    FakeStream(Box<RawValue>),
}

enum HttpStep {
    Next,
    Done(Option<HttpHookOutcome>),
}

enum PlanStep {
    Answer(ChatLoopResult),
    Next,
    Followup,
}

struct HookRun<'run> {
    chat: &'run ChatLoopCall<'run>,
    gate: &'run AgenticGate,
    settings: &'run AgenticSettings,
    fingerprint: &'run str,
}

pub async fn run_http_chat_hooks<Continuation>(
    call: &ProviderChatCall<'_>,
    continuation: &Continuation,
) -> Result<Option<HttpHookOutcome>, ProviderHookError>
where
    Continuation: ChatContinuation + ?Sized,
{
    let chat = call.chat;
    let tools = parse_tools(chat.optional_params)?;
    let settings = read_settings(chat.kwargs)?;
    for callback in call.callbacks {
        let step = callback_step(callback.as_ref(), chat, &tools, &settings, continuation).await?;
        if let HttpStep::Done(outcome) = step {
            return Ok(outcome);
        }
    }
    if !is_set(chat.kwargs, CONVERTED_STREAM_KEY) {
        return Ok(None);
    }
    tracing::debug!(
        "WebSearchInterception: No tool call made, converting non-streaming chat completion to fake stream"
    );
    Ok(Some(HttpHookOutcome::FakeStream(chat.response.to_owned())))
}

// the safety check sits outside the guard, so its bounded-loop and cycle errors end the call
async fn callback_step<Continuation>(
    callback: &dyn AgenticCallback,
    chat: &ChatLoopCall<'_>,
    tools: &[FollowupMessage],
    settings: &AgenticSettings,
    continuation: &Continuation,
) -> Result<HttpStep, ProviderHookError>
where
    Continuation: ChatContinuation + ?Sized,
{
    let Some(gate) = asked_gate(callback, chat, tools).await else {
        return Ok(HttpStep::Next);
    };
    if !gate.run {
        return Ok(HttpStep::Next);
    }
    let fingerprint = check_loop_safety(
        &gate.tools,
        &settings.fingerprints,
        settings.depth,
        settings.max_loops,
        chat.model,
    )?;
    let run = HookRun {
        chat,
        gate: &gate,
        settings,
        fingerprint: &fingerprint,
    };
    let guarded = plan_or_run(callback, &run, continuation).await;
    Ok(guarded.unwrap_or_else(|error| {
        tracing::error!(
            "LiteLLM.AgenticHookError: Exception in chat completion agentic hooks: {error}"
        );
        HttpStep::Next
    }))
}

// a failing gate has its own guard here, unlike the OpenAI loop, and only moves on to the next callback
async fn asked_gate(
    callback: &dyn AgenticCallback,
    chat: &ChatLoopCall<'_>,
    tools: &[FollowupMessage],
) -> Option<AgenticGate> {
    chat_gate(callback, chat, tools, chat.stream)
        .await
        .inspect_err(|error| {
            tracing::error!(
                "LiteLLM.AgenticHookError: Exception in async_should_run_chat_completion_agentic_loop: {error}"
            );
        })
        .ok()
}

async fn plan_or_run<Continuation>(
    callback: &dyn AgenticCallback,
    run: &HookRun<'_>,
    continuation: &Continuation,
) -> Result<HttpStep, ChatCallError<Continuation::Error>>
where
    Continuation: ChatContinuation + ?Sized,
{
    let chat = run.chat;
    let hook_kwargs = provider_kwargs(chat)?;
    let loop_call = AgenticLoopCall {
        tools: &run.gate.tools,
        model: chat.model,
        messages: chat.messages,
        response: chat.response,
        optional_params: chat.optional_params,
        logging: chat.logging.agentic(),
        stream: chat.stream,
        kwargs: &hook_kwargs,
    };
    if !callback.overrides_chat_plan() {
        let answer = run_and_send(callback, &loop_call, continuation).await?;
        return Ok(HttpStep::Done(answer.map(HttpHookOutcome::Loop)));
    }
    let plan = callback.build_chat_agentic_loop_plan(&loop_call).await?;
    let answer = match plan_step(callback, chat, &plan)? {
        PlanStep::Answer(answer) => answer,
        PlanStep::Next => return Ok(HttpStep::Next),
        PlanStep::Followup => {
            execute_plan(&PlanFollowup {
                plan: &plan,
                chat,
                settings: run.settings,
                fingerprint: run.fingerprint,
                continuation,
            })
            .await?
        }
    };
    Ok(HttpStep::Done(Some(HttpHookOutcome::Loop(answer))))
}

// the branches LiteLLM takes on a built plan before it runs the follow-up
fn plan_step(
    callback: &dyn AgenticCallback,
    chat: &ChatLoopCall<'_>,
    plan: &AgenticLoopPlan,
) -> Result<PlanStep, serde_json::Error> {
    if let Some(response) = &plan.response_override {
        // LiteLLM returns whatever the hook set, and the caller of this loop needs a chat response
        from_str::<ChatResponse>(response.get())?;
        return Ok(PlanStep::Answer(ChatLoopResult::Response(response.clone())));
    }
    if plan.terminate {
        let name = callback.callback_name();
        let reason = plan.stop_reason.as_deref().unwrap_or("None");
        tracing::debug!("Agentic chat loop terminated by callback={name} reason={reason}");
        return Ok(PlanStep::Answer(ChatLoopResult::Response(
            chat.response.to_owned(),
        )));
    }
    if plan.run_agentic_loop {
        Ok(PlanStep::Followup)
    } else {
        Ok(PlanStep::Next)
    }
}
