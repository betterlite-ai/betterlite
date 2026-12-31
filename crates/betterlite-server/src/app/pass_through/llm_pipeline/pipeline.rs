pub mod call_args;
pub mod direct;
mod keepalive;
mod reply;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::PassthroughReply;
use betterlite_core::api::passthrough_call::success::PassthroughLog;
use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_core::dispatch::llm_passthrough::entry::execute;
use betterlite_core::dispatch::llm_passthrough::ports::{BlockedModels, PassthroughCallPort};
use betterlite_core::operation::llm_passthrough::LlmPassthroughRequest;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_passthrough::passthrough_processor::{
    BaseProcessCall, LlmRequestProcessor, ProcessedReply,
};
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;
use tokio::sync::Mutex;

use self::call_args::{passthrough_args, route_input};
use self::direct::{DirectCall, DirectParts};
use self::keepalive::{kept_alive, ping_interval};
use self::reply::{Shaped, shaped, unbuffered};
use super::errors::{FailureContext, PassthroughFailure, PipelineError};
use super::hooks::ReplyHooksAdapter;
use super::views::RouteViews;
use crate::api::llm_api_exception::{LlmApiFailure, logged_model_id};
use crate::app::inference::user_router::UserRouterSource;
use crate::app::inference::user_router::passthrough::CallerRouters;
use crate::failure_hook::ports::RequestStatus;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::route_hooks::{during_call_hook, update_request_status};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CALL_ID: &str = "litellm_call_id";

// base_process_llm_request for route type allm_passthrough_route, built once per server by LlmPipelinePorts
#[derive(Clone)]
pub struct LlmPipeline {
    pub state: Arc<ServerState>,
    pub pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    // the router's allm_passthrough_route, asked only while a router is installed
    pub router: Arc<dyn PassthroughCallPort>,
    pub views: Arc<RouteViews>,
    pub direct: Arc<DirectParts>,
    pub hooks: Arc<ReplyHooksAdapter>,
    // the one source every request's user_config builds its own router from
    pub users: Arc<UserRouterSource>,
}

// What _handle_llm_api_exception reads off the processor when a step fails: self.data as it stands, the call id and the logging object
#[derive(Default)]
struct Held {
    data: JsonMap,
    call_id: Option<String>,
    logging: Option<Arc<Mutex<PassthroughLog>>>,
}

#[async_trait]
impl<Router> LlmRequestProcessor<UserAPIKeyAuth, Router> for LlmPipeline
where
    Router: Send + Sync + 'static,
{
    type Error = PassthroughFailure;

    async fn base_process_llm_request(
        &self,
        call: BaseProcessCall<'_, UserAPIKeyAuth, Router>,
    ) -> Result<ProcessedReply, PassthroughFailure> {
        match ping_interval(&self.state, call.record) {
            Some(ping) => Box::pin(kept_alive(self, &call, ping)).await,
            None => Box::pin(self.processed(&call)).await,
        }
    }
}

impl LlmPipeline {
    // _process_llm_request: the steps, and on a failure what the call had reached
    async fn processed<Router>(
        &self,
        call: &BaseProcessCall<'_, UserAPIKeyAuth, Router>,
    ) -> Result<ProcessedReply, PassthroughFailure>
    where
        Router: Sync,
    {
        let mut held = Held::default();
        match Box::pin(self.attempt(call, &mut held)).await {
            Ok(reply) => Ok(reply),
            Err(kind) => Err(failure(kind, held).await),
        }
    }

    async fn attempt<Router>(
        &self,
        call: &BaseProcessCall<'_, UserAPIKeyAuth, Router>,
        held: &mut Held,
    ) -> Result<ProcessedReply, LlmApiFailure>
    where
        Router: Sync,
    {
        let PreCallOutput { data, logging } = self.prepared(call, held).await?;
        let call_id = logging.litellm_call_id.clone();
        let lent = Arc::new(Mutex::new(PassthroughLog {
            state: logging,
            correlation: CorrelationContext::default(),
            success: self.direct.success.clone(),
        }));
        held.data = data;
        held.call_id = Some(call_id.clone());
        held.logging = Some(Arc::clone(&lent));
        let reply = Box::pin(self.routed(call.key, call.model, held, lent)).await?;
        let proxy_logging = &self.state.shared.proxy_logging;
        update_request_status(proxy_logging, &call_id, RequestStatus::Success).await;
        let reshaped = Box::pin(shaped(self, call, held, reply)).await?;
        match reshaped {
            Shaped::Answered(answer) => Ok(answer),
            Shaped::Unbuffered(upstream) => Box::pin(unbuffered(self, call, held, upstream)).await,
        }
    }

    // the shared pre-call step over the record; a refusal keeps the data it had reached
    async fn prepared<Router>(
        &self,
        call: &BaseProcessCall<'_, UserAPIKeyAuth, Router>,
        held: &mut Held,
    ) -> Result<PreCallOutput, LlmApiFailure>
    where
        Router: Sync,
    {
        let input = PreCallInput {
            data: call.record.clone().into_iter().collect(),
            request: call.request,
            key: call.key,
            route_type: RouteType::LlmPassthroughRoute,
            version: Some(VERSION),
            model: call.model,
            skip_guardrails: false,
        };
        let refused = match self.pre_call.pre_call(input).await {
            Ok(output) => return Ok(output),
            Err(refused) => refused,
        };
        let stamped = refused.data.get(CALL_ID).and_then(JsonValue::as_str);
        held.call_id = stamped.map(str::to_owned);
        held.data = refused.data;
        Err(LlmApiFailure::from(refused.failure))
    }

    // gather(during_call_hook, route_request) over self.data: the first failure ends both, and what the hook writes stays on the data
    async fn routed(
        &self,
        key: &UserAPIKeyAuth,
        model: Option<&str>,
        held: &mut Held,
        logging: Arc<Mutex<PassthroughLog>>,
    ) -> Result<PassthroughReply, LlmApiFailure> {
        let args = passthrough_args(&held.data, model).map_err(PipelineError::from)?;
        let shared = &self.state.shared;
        // LiteLLM's llm_router is None until a router is installed
        let installed = shared.router_views.current().is_some();
        let views: Arc<dyn VideoRouteView + Send + Sync> = Arc::<RouteViews>::clone(&self.views);
        let blocked: Arc<dyn BlockedModels> = Arc::<RouteViews>::clone(&self.views);
        let request = LlmPassthroughRequest {
            args: Box::new(args),
            route: route_input(&held.data, key),
            router: installed.then(|| Arc::clone(&self.router)),
            view: installed.then_some(views),
            blocked,
            direct: Arc::new(DirectCall {
                logging,
                parts: Arc::clone(&self.direct),
            }),
            user_router: Arc::new(CallerRouters {
                source: Arc::clone(&self.users),
                caller: Arc::new(key.clone()),
            }),
        };
        let routed = execute(request).map_err(LlmApiFailure::from);
        let call_type = HookCallType::Known(CallType::AllmPassthroughRoute);
        let during = during_call_hook(&shared.proxy_logging, &mut held.data, key, call_type)
            .map_err(LlmApiFailure::from);
        let ((), reply) = try_join(Box::pin(during), Box::pin(routed)).await?;
        Ok(reply)
    }
}

// the failure with what the call had reached; the model id comes from the logging state the call wrote
async fn failure(kind: LlmApiFailure, held: Held) -> PassthroughFailure {
    let model_id = match &held.logging {
        Some(logging) => logged_model_id(&logging.lock().await.state),
        None => None,
    };
    let context = FailureContext {
        data: held.data,
        call_id: held.call_id,
        model_id,
        version: Some(VERSION.to_owned()),
    };
    PassthroughFailure {
        kind,
        context: Box::new(context),
    }
}
