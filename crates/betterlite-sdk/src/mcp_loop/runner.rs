use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::block_in_place;

use async_trait::async_trait;
use betterlite_config::sections::responses_mcp_execute::Settings as ExecuteSettings;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::{ApiLimits, JsonBoundary};
use betterlite_core::api::chat_mcp_loop::ChatMcpLoop;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::{
    ChatMcpLoopInput, ChatMcpLoopResult, Completion, CompletionTransport, ExecutionContext,
};
use betterlite_core::api::chat_mcp_plans::ChatMcpPlanError;
use betterlite_core::api::chat_mcp_plans::ChatMcpPlans;
use betterlite_core::api::chat_mcp_plans::records::{
    ChatMcpPlansResult, InitialAction, InitialCall, InitialReply,
};
use betterlite_core::api::responses_mcp_discovery::error::ResponsesMcpDiscoveryError;
use betterlite_core::api::responses_mcp_discovery::records::{
    DiscoverySettings, ResponsesMcpDiscoveryResult,
};
use betterlite_core::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecute;
use betterlite_core::api::responses_mcp_selection::records::SelectionSettings;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_mcp::request_headers::client_headers::MCP_AUTH_HEADER;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatError;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::target::CallTarget;
use crate::completion_call::error::CompletionCallError;
use crate::completion_call::ports::McpLoopRunner;
use crate::completion_request::call::PreparedCall;

use super::convert::{McpServerSettings, plan_input, resolve_servers};
use super::error::McpLoopSetupError;
use super::outcome::{attach_metadata, convert_outcome, execute_context, outcome_of_loop};
use super::service::{McpService, McpServiceError, McpTransports};

// LiteLLM's MCP client defaults to 60s per request; the whole gateway loop gets a wider bound.
const PLAN_TIMEOUT: Duration = Duration::from_secs(60);
const LOOP_TIMEOUT: Duration = Duration::from_secs(300);

pub struct ChatMcpRunner {
    pub(crate) service: McpService,
    runtime: Handle,
    counter: CollectedCounter,
    limits: ApiLimits,
    clock: fn() -> i64,
    plan_timeout: Duration,
    loop_timeout: Duration,
}

impl ChatMcpRunner {
    pub fn new(
        settings: BTreeMap<String, McpServerSettings>,
        transports: &McpTransports,
        clock: fn() -> i64,
        limits: ApiLimits,
        runtime: Handle,
    ) -> Result<Self, McpLoopSetupError> {
        let servers = resolve_servers(settings)?;
        let counter = CollectedCounter::bundled().ok_or(McpLoopSetupError::Counter)?;
        Ok(Self {
            service: McpService::new(transports, servers, clock),
            runtime,
            counter,
            limits,
            clock,
            plan_timeout: PLAN_TIMEOUT,
            loop_timeout: LOOP_TIMEOUT,
        })
    }

    async fn plan(
        &self,
        call: &PreparedCall,
    ) -> Result<ChatMcpPlansResult<Json>, CompletionCallError> {
        let input = plan_input(call)?;
        let known_bytes = serde_json::to_vec(&(&input.messages, &input.tools, &input.parameters))
            .map_err(CompletionCallError::from)?
            .len();
        // The injected clock owns the plan's start time; a value no timestamp can hold is a typed failure.
        let seconds = (self.clock)();
        let planned_at = DateTime::<Utc>::from_timestamp(seconds, 0)
            .map(SystemTime::from)
            .ok_or(CompletionCallError::Clock { value: seconds })?;
        let context = CallContext::start(CallInputs {
            now: || planned_at,
            id: Uuid::new_v4,
            deadline: None,
            privacy: false,
        });
        let plans = ChatMcpPlans {
            discovery: ResponsesMcpDiscovery::new(
                self.service.clone(),
                self.service.clone(),
                self.service.clone(),
                DiscoverySettings {
                    header_name: MCP_AUTH_HEADER.to_owned(),
                    tags: SelectionSettings::default(),
                },
                self.limits,
            ),
            catalog: self.service.clone(),
            timeout: self.plan_timeout,
        };
        plans
            .prepare::<(), ()>(&input, &context, JsonBoundary { known_bytes })
            .await
            .map_err(plan_error)
    }

    async fn run_loop(
        &self,
        plan: &ChatMcpPlansResult<Json>,
        initial: ChatMcpLoopResult<'static>,
        transport: &TargetTransport<'_>,
    ) -> Result<CallOutcome, CompletionCallError> {
        let (follow_up, discovery) = plan_calls(plan)?;
        let context = execute_context(plan);
        let executor = ResponsesMcpExecute {
            port: &self.service,
            logging: &self.service,
            settings: ExecuteSettings::default(),
            limits: self.limits,
            prefixes: PrefixPolicy::default(),
            timeout: self.loop_timeout,
        };
        let gateway = ChatMcpLoop {
            transport,
            executor,
            counter: &self.counter,
            clock: self.clock,
            timeout: self.loop_timeout,
        };
        let result = gateway
            .run(ChatMcpLoopInput {
                initial,
                follow_up,
                openai_tools: &plan.openai_tools,
                execution: ExecutionContext {
                    tool_server_map: &discovery.tool_server_map,
                    headers: &discovery.context.headers,
                    context: &context,
                },
            })
            .await;
        match result {
            Ok(value) => outcome_of_loop(value).await,
            Err(error) => Err(CompletionCallError::McpLoop(Box::new(error))),
        }
    }
}

fn reply_kind(outcome: &CallOutcome) -> Result<InitialReply, CompletionCallError> {
    match outcome {
        CallOutcome::Response(json) => {
            if serde_json::from_value::<Completion>(serde_json::to_value(json)?).is_ok() {
                Ok(InitialReply::Completion)
            } else {
                Ok(InitialReply::Other)
            }
        }
        CallOutcome::ChatStream(_) => Ok(InitialReply::Stream),
        CallOutcome::ResponsesStream(_) => Ok(InitialReply::Other),
    }
}

fn plan_calls(
    plan: &ChatMcpPlansResult<Json>,
) -> Result<(&InitialCall, &ResponsesMcpDiscoveryResult<Json>), CompletionCallError> {
    let Some(follow_up) = plan.follow_up.as_ref() else {
        return Err(CompletionCallError::Conversion {
            message: "the MCP plan carries no follow-up call".to_owned(),
        });
    };
    let Some(discovery) = plan.discovery.as_ref() else {
        return Err(CompletionCallError::Conversion {
            message: "the MCP plan discovered no servers".to_owned(),
        });
    };
    Ok((follow_up, discovery))
}

// Its owner is the last SessionCore reference, so no call can register cleanup after this drain closes.
impl Drop for ChatMcpRunner {
    fn drop(&mut self) {
        self.service.cancelled.cancel();
        self.service.tracker.close();
        match Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
                block_in_place(|| self.runtime.block_on(self.service.tracker.wait()));
            }
            Ok(_) | Err(_) => std::thread::scope(|scope| {
                scope
                    .spawn(|| self.runtime.block_on(self.service.tracker.wait()))
                    .join()
                    .expect("the MCP cleanup waiter thread completes");
            }),
        }
    }
}

#[async_trait]
impl McpLoopRunner for ChatMcpRunner {
    async fn run(
        &self,
        call: &PreparedCall,
        target: &dyn CallTarget,
        _acompletion: bool,
    ) -> Result<CallOutcome, CompletionCallError> {
        let plan = self.plan(call).await?;
        let request: RequestMap = serde_json::from_value(serde_json::to_value(&plan.initial)?)?;
        let mut outcome = target
            .call(request, None)
            .await
            .map_err(CompletionCallError::Call)?;
        let reply = reply_kind(&outcome)?;
        match plan.after_initial(reply) {
            InitialAction::Return => Ok(outcome),
            InitialAction::AttachMetadata => {
                attach_metadata(&mut outcome, &plan.openai_tools)?;
                Ok(outcome)
            }
            InitialAction::RunTools => {
                let transport = TargetTransport {
                    target,
                    failure: Mutex::new(None),
                };
                let initial = convert_outcome::<CompletionCallError>(outcome)?;
                let result = self.run_loop(&plan, initial, &transport).await;
                // A follow-up model call failed inside the loop, and the loop can only report its own error type.
                let failure = transport
                    .failure
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take());
                failure.map_or(result, Err)
            }
        }
    }
}

// The loop's transport asks the same calling target for its follow-up model call.
struct TargetTransport<'target> {
    target: &'target dyn CallTarget,
    failure: Mutex<Option<CompletionCallError>>,
}

#[async_trait]
impl CompletionTransport for TargetTransport<'_> {
    async fn complete(
        &self,
        call: &InitialCall,
    ) -> Result<ChatMcpLoopResult<'static>, ChatMcpError> {
        let encoded = serde_json::to_value(call)?;
        let request: RequestMap = serde_json::from_value(encoded)?;
        match self.target.call(request, None).await {
            Ok(outcome) => convert_outcome(outcome),
            Err(error) => {
                if let Ok(mut slot) = self.failure.lock() {
                    *slot = Some(CompletionCallError::Call(error));
                }
                // The loop only sees that the follow-up failed; the calling target's error replaces this.
                Err(ChatMcpError::Completion(ChatError::Timeout))
            }
        }
    }
}

fn plan_error(error: ChatMcpPlanError<McpServiceError>) -> CompletionCallError {
    if let ChatMcpPlanError::Discovery(
        ResponsesMcpDiscoveryError::Listing(McpServiceError::Denied(names))
        | ResponsesMcpDiscoveryError::AllowedServers(McpServiceError::Denied(names)),
    ) = &error
    {
        return denied(names);
    }
    CompletionCallError::McpPlan(Box::new(error))
}

fn denied(names: &str) -> CompletionCallError {
    CompletionCallError::Dispatch(DispatchError::Rejected {
        status: 403,
        error_type: "permission_error".to_owned(),
        param: None,
        code: "403".to_owned(),
        message: format!("The key is not allowed to access the requested MCP servers: {names}"),
    })
}
