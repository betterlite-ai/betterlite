use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::mpsc;

use async_trait::async_trait;
use betterlite_config::sections::responses_mcp_execute::Settings as ExecuteSettings;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::{ApiLimits, JsonBoundary};
use betterlite_core::api::chat_mcp_loop::ChatMcpLoop;
use betterlite_core::api::chat_mcp_loop::records::{
    ChatMcpLoopInput, ChatMcpLoopResult, Completion, CompletionTransport, ExecutionContext,
};
use betterlite_core::api::chat_mcp_plans::ChatMcpPlans;
use betterlite_core::api::chat_mcp_plans::records::{
    ChatMcpPlansInput, ChatMcpPlansResult, InitialAction, InitialCall, InitialReply,
};
use betterlite_core::api::responses_mcp_discovery::records::{
    DiscoverySettings, ResponsesMcpDiscoveryResult,
};
use betterlite_core::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecute;
use betterlite_core::api::responses_mcp_selection::records::SelectionSettings;
use betterlite_mcp::request_headers::client_headers::MCP_AUTH_HEADER;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_models::decisions::Json;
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
use super::runner_support::plan_error;
use super::service::{McpService, McpTransports};
use super::transport::{TargetProxy, TargetTransport, drive_target_task};
use super::{CallContext as Context, Catalog, Execute, Grants, Listing, Log, PortRunner, Registry};
type Outcome = Result<CallOutcome, CompletionCallError>;
// LiteLLM's MCP client defaults to 60s per request; the whole gateway loop gets a wider bound.
const PLAN_TIMEOUT: Duration = Duration::from_secs(60);
const LOOP_TIMEOUT: Duration = Duration::from_secs(300);
pub struct ChatMcpRunner {
    pub(crate) service: McpService,
    runtime: Handle,
    counter: CollectedCounter,
    limits: ApiLimits,
    clock: fn() -> i64,
    pub(super) plan_timeout: Duration,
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
        if runtime.runtime_flavor() != RuntimeFlavor::MultiThread {
            return Err(McpLoopSetupError::RuntimeFlavor);
        }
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
}

impl<P> PortRunner<P>
where
    P: Clone + Listing<Auth = Json> + Catalog + Grants + Registry + Execute + Log,
{
    pub async fn plan(
        &self,
        input: &ChatMcpPlansInput<Json>,
    ) -> Result<ChatMcpPlansResult<Json>, CompletionCallError> {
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
                self.discovery.clone(),
                self.limits,
            ),
            catalog: self.service.clone(),
            timeout: self.plan_timeout,
        };
        plans
            .prepare::<(), ()>(input, &context, JsonBoundary { known_bytes })
            .await
            .map_err(self.error)
    }

    pub async fn run_loop<'a>(
        &'a self,
        plan: &'a ChatMcpPlansResult<Json>,
        initial: ChatMcpLoopResult<'static>,
        transport: &'a dyn CompletionTransport,
        context: &'a Context,
    ) -> Result<ChatMcpLoopResult<'a>, CompletionCallError> {
        if plan.follow_up.is_none() {
            return Ok(initial);
        }
        let (follow_up, discovery) = plan_calls(plan)?;
        let executor = ResponsesMcpExecute {
            port: &self.service,
            logging: &self.service,
            settings: self.settings,
            limits: self.limits,
            prefixes: self.prefixes.clone(),
            timeout: self.loop_timeout,
        };
        let gateway = ChatMcpLoop {
            transport,
            executor,
            counter: self
                .counter
                .as_ref()
                .ok_or_else(|| CompletionCallError::Conversion {
                    message: McpLoopSetupError::Counter.to_string(),
                })?,
            clock: self.clock,
            timeout: self.loop_timeout,
        };
        gateway
            .run(ChatMcpLoopInput {
                initial,
                follow_up,
                openai_tools: &plan.openai_tools,
                execution: ExecutionContext {
                    tool_server_map: &discovery.tool_server_map,
                    headers: &discovery.context.headers,
                    context,
                },
            })
            .await
            .map_err(|error| CompletionCallError::McpLoop(Box::new(error)))
    }
    async fn execute(
        &self,
        call: &PreparedCall,
        target: &dyn CallTarget,
    ) -> Result<CallOutcome, CompletionCallError> {
        let plan = self.plan(&plan_input(call)?).await?;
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
                let context = execute_context(&plan);
                let result = match self.run_loop(&plan, initial, &transport, &context).await {
                    Ok(follow_up) => outcome_of_loop(follow_up).await,
                    Err(error) => Err(error),
                };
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

#[async_trait]
impl<P> McpLoopRunner for PortRunner<P>
where
    P: Clone + Listing<Auth = Json> + Catalog + Grants + Registry + Execute + Log,
{
    async fn run(&self, call: &PreparedCall, target: &dyn CallTarget, _: bool) -> Outcome {
        self.execute(call, target).await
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

// Every call task is tracked until its sessions have registered and finished their cleanup.
impl Drop for ChatMcpRunner {
    fn drop(&mut self) {
        self.service.cancelled.cancel();
        self.service.tracker.close();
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
        let cancellation = self.service.cancelled.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let service = self.service.for_call(cancellation);
        let cleanup = service.tracker.clone();
        let (sender, receiver) = mpsc::channel(1);
        let proxy = TargetProxy { requests: sender };
        let worker = PortRunner {
            discovery: DiscoverySettings {
                header_name: MCP_AUTH_HEADER.to_owned(),
                tags: SelectionSettings::default(),
            },
            prefixes: PrefixPolicy::default(),
            settings: ExecuteSettings::default(),
            error: plan_error,
            service,
            counter: Some(self.counter.clone()),
            limits: self.limits,
            clock: self.clock,
            plan_timeout: self.plan_timeout,
            loop_timeout: self.loop_timeout,
        };
        let prepared = call.clone();
        let task = self.service.tracker.spawn_on(
            async move {
                let result = worker.execute(&prepared, &proxy).await;
                drop(proxy);
                cleanup.close();
                cleanup.wait().await;
                result
            },
            &self.runtime,
        );
        drive_target_task(task, receiver, target).await
    }
}
