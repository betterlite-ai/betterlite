use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, AgenticLoopRequestPatch, JsonMap};

use crate::api::chat_agentic_loop::tests::support::{hook_failure, json_map, messages};

pub(crate) const SECOND_ANSWER: &str =
    r#"{"id":"chatcmpl-2","object":"chat.completion","created":2,"model":"gpt-4o","choices":[]}"#;

pub(crate) const GATE_TOOLS: &str = r#"[{"id":"call_1","function":{"name":"litellm_web_search"}}]"#;

#[derive(Clone)]
pub(crate) struct HookRecord {
    pub hook: &'static str,
    pub stream: bool,
    pub kwargs: JsonMap,
    pub tools: JsonMap,
    pub request_tools: usize,
}

#[derive(Default)]
pub(crate) struct ChatScript {
    pub plan_override: bool,
    pub gate: Option<Result<AgenticGate, AgenticHookError>>,
    pub run: Option<Result<Option<AgenticLoopRequestPatch>, AgenticHookError>>,
    pub plan: Option<Result<AgenticLoopPlan, AgenticHookError>>,
}

pub(crate) struct ChatScripted {
    plan_override: bool,
    gate: Mutex<Option<Result<AgenticGate, AgenticHookError>>>,
    run: Mutex<Option<Result<Option<AgenticLoopRequestPatch>, AgenticHookError>>>,
    plan: Mutex<Option<Result<AgenticLoopPlan, AgenticHookError>>>,
    records: Mutex<Vec<HookRecord>>,
}

impl ChatScripted {
    pub(crate) fn new(script: ChatScript) -> Arc<Self> {
        Arc::new(Self {
            plan_override: script.plan_override,
            gate: Mutex::new(script.gate),
            run: Mutex::new(script.run),
            plan: Mutex::new(script.plan),
            records: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn records(&self) -> Vec<HookRecord> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn hooks(&self) -> Vec<&'static str> {
        self.records().iter().map(|record| record.hook).collect()
    }

    fn answer<T>(&self, record: HookRecord, slot: &Mutex<Option<T>>) -> Option<T> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
        slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

fn loop_record(hook: &'static str, call: &AgenticLoopCall<'_>) -> HookRecord {
    HookRecord {
        hook,
        stream: call.stream,
        kwargs: call.kwargs.clone(),
        tools: call.tools.clone(),
        request_tools: 0,
    }
}

#[async_trait]
impl AgenticCallback for ChatScripted {
    fn callback_name(&self) -> &'static str {
        "chat-scripted"
    }

    fn overrides(&self) -> AgenticOverrides {
        AgenticOverrides::default()
    }

    async fn should_run_chat_agentic_loop(
        &self,
        call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        let record = HookRecord {
            hook: "gate",
            stream: call.stream,
            kwargs: call.kwargs.clone(),
            tools: JsonMap::new(),
            request_tools: call.tools.map_or(0, <[_]>::len),
        };
        self.answer(record, &self.gate)
            .unwrap_or(Ok(AgenticGate::default()))
    }

    async fn build_chat_agentic_loop_plan(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        self.answer(loop_record("plan", call), &self.plan)
            .unwrap_or(Ok(AgenticLoopPlan::default()))
    }

    async fn run_chat_agentic_loop(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<Option<AgenticLoopRequestPatch>, AgenticHookError> {
        self.answer(loop_record("run", call), &self.run)
            .unwrap_or(Ok(None))
    }

    fn overrides_chat_plan(&self) -> bool {
        self.plan_override
    }
}

pub(crate) fn running() -> AgenticGate {
    AgenticGate {
        run: true,
        tools: json_map(&[("tool_calls", GATE_TOOLS)]),
    }
}

pub(crate) fn followup_patch(model: Option<&str>) -> AgenticLoopRequestPatch {
    AgenticLoopRequestPatch {
        model: model.map(str::to_owned),
        messages: Some(messages()),
        tools: None,
        max_tokens: None,
        optional_params: json_map(&[("temperature", "0.1")]),
        kwargs: json_map(&[("metadata", r#"{"tag":"followup"}"#)]),
    }
}

pub(crate) fn run_callback(patch: Option<AgenticLoopRequestPatch>) -> Arc<ChatScripted> {
    ChatScripted::new(ChatScript {
        plan_override: false,
        gate: Some(Ok(running())),
        run: Some(Ok(patch)),
        plan: None,
    })
}

pub(crate) fn plan_callback(plan: Result<AgenticLoopPlan, AgenticHookError>) -> Arc<ChatScripted> {
    ChatScripted::new(ChatScript {
        plan_override: true,
        gate: Some(Ok(running())),
        run: None,
        plan: Some(plan),
    })
}

pub(crate) fn gate_error_callback() -> Arc<ChatScripted> {
    ChatScripted::new(ChatScript {
        plan_override: false,
        gate: Some(Err(hook_failure("gate boom"))),
        run: None,
        plan: None,
    })
}

pub(crate) fn listed(items: &[&Arc<ChatScripted>]) -> Vec<Arc<dyn AgenticCallback>> {
    items
        .iter()
        .map(|item| {
            let callback: Arc<dyn AgenticCallback> = Arc::<ChatScripted>::clone(item);
            callback
        })
        .collect()
}

pub(crate) fn keys(map: &JsonMap) -> Vec<&str> {
    map.keys().map(String::as_str).collect()
}
