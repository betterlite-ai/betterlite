mod direct;
mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;
use serde::de::DeserializeOwned;

use self::direct::SkillDirect;
use super::executors::BLOBS_KEY;
use super::{Blobs, SkillArgs, SkillCalls};
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::llm_api_exception::{
    FailureCall, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::app::inference::json_tail::{JsonAnswer, PipelineError, TailCall, finish_json};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::app::inference::router_routing::agents::AgentRoute;
use crate::failure_hook::ports::RequestStatus;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::route_hooks::{during_call_hook, update_request_status};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CALL_ID: &str = "litellm_call_id";
const NO_STREAM: u16 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillOperation {
    Create,
    List,
    Get,
    Delete,
}

impl SkillOperation {
    const fn route_type(self) -> RouteType {
        match self {
            Self::Create => RouteType::CreateSkill,
            Self::List => RouteType::ListSkills,
            Self::Get => RouteType::GetSkill,
            Self::Delete => RouteType::DeleteSkill,
        }
    }

    const fn hook_call_type(self) -> HookCallType {
        match self {
            Self::Create => HookCallType::Known(CallType::AcreateSkill),
            Self::List => HookCallType::Unlisted("alist_skills"),
            Self::Get => HookCallType::Unlisted("aget_skill"),
            Self::Delete => HookCallType::Unlisted("adelete_skill"),
        }
    }
}

// what a skill route hands base_process_llm_request: its data with api_base among it, the uploaded files, the key and the request
pub struct SkillCall<'call> {
    pub operation: SkillOperation,
    pub key: &'call UserAPIKeyAuth,
    pub request: &'call Parts,
    pub data: SkillArgs,
    pub blobs: Blobs,
}

pub struct SkillProcessor {
    state: Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    calls: Arc<SkillCalls>,
}

struct Routed<'step> {
    base: Option<JsonValue>,
    logging: &'step Arc<Mutex<LoggingState>>,
    calls: &'step RouterCalls,
}

struct Held {
    data: JsonMap,
    call_id: Option<String>,
    logging: Option<Arc<Mutex<LoggingState>>>,
}

impl SkillProcessor {
    #[must_use]
    pub fn new(state: &Arc<ServerState>) -> Self {
        Self {
            state: Arc::clone(state),
            step: pre_call_step(state),
            calls: Arc::new(SkillCalls::new(state)),
        }
    }

    pub async fn run<Body>(&self, call: SkillCall<'_>) -> Result<JsonAnswer<Body>, Response>
    where
        Body: DeserializeOwned,
    {
        let mut held = Held {
            data: JsonMap::new(),
            call_id: None,
            logging: None,
        };
        match Box::pin(self.attempt(&call, &mut held)).await {
            Ok(answer) => Ok(answer),
            Err(failure) => Err(Box::pin(self.failed(failure, call.key, held)).await),
        }
    }

    async fn attempt<Body>(
        &self,
        call: &SkillCall<'_>,
        held: &mut Held,
    ) -> Result<JsonAnswer<Body>, LlmApiFailure>
    where
        Body: DeserializeOwned,
    {
        let (output, base) = self.prepared(call, held).await?;
        let PreCallOutput { data, logging } = output;
        let call_id = logging.litellm_call_id.clone();
        held.data = data;
        held.call_id = Some(call_id.clone());
        let calls = router_calls(&self.state).map_err(|error| {
            LlmApiFailure::from(Raised {
                status: None,
                message: error.to_string(),
            })
        })?;
        // a create's files wait in the router's handoff until the call ends, so every attempt sends the same bytes
        let held_files = (!call.blobs.is_empty() && call.operation == SkillOperation::Create)
            .then(|| calls.uploads.skills.insert(&call_id, call.blobs.clone()));
        if let Some(guard) = &held_files {
            held.data
                .insert(BLOBS_KEY.to_owned(), JsonValue::String(guard.key.clone()));
        }
        let logging = Arc::new(Mutex::new(logging));
        held.logging = Some(Arc::clone(&logging));
        let routed = Routed {
            base,
            logging: &logging,
            calls: &calls,
        };
        let outcome = Box::pin(self.call_steps(call, &mut held.data, routed)).await?;
        let proxy_logging = &self.state.shared.proxy_logging;
        update_request_status(proxy_logging, &call_id, RequestStatus::Success).await;
        self.finished(call, held, outcome).await
    }

    // the pre-call step over the route's data; the route's base waits for the direct branch, since a base in the data would skip the route checks
    async fn prepared(
        &self,
        call: &SkillCall<'_>,
        held: &mut Held,
    ) -> Result<(PreCallOutput, Option<JsonValue>), LlmApiFailure> {
        let mut body = serde_json::to_value(&call.data)
            .and_then(serde_json::from_value::<JsonMap>)
            .map_err(PipelineError::from)?;
        if body.contains_key(BLOBS_KEY) {
            return Err(LlmApiFailure::from(Raised {
                status: Some(400),
                message: format!("{BLOBS_KEY} is reserved for the route"),
            }));
        }
        let base = body.remove("api_base");
        let model = body
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let input = PreCallInput {
            data: body,
            request: call.request,
            key: call.key,
            route_type: call.operation.route_type(),
            version: Some(VERSION),
            model: model.as_deref(),
            skip_guardrails: false,
        };
        let output = self.step.pre_call(input).await.map_err(|error| {
            held.call_id = error
                .data
                .get(CALL_ID)
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            held.data = error.data;
            LlmApiFailure::from(error.failure)
        })?;
        Ok((output, base))
    }

    async fn finished<Body>(
        &self,
        call: &SkillCall<'_>,
        held: &mut Held,
        outcome: MessagesOutcome,
    ) -> Result<JsonAnswer<Body>, LlmApiFailure>
    where
        Body: DeserializeOwned,
    {
        let MessagesOutcome::Message { body, hidden } = outcome else {
            return Err(LlmApiFailure::from(Raised {
                status: Some(NO_STREAM),
                message: "skill calls do not stream".to_owned(),
            }));
        };
        let tail = TailCall {
            state: &self.state,
            key: call.key,
            request: call.request,
            call_id: held.call_id.as_deref(),
            version: VERSION,
        };
        finish_json::<Body>(&tail, &mut held.data, body, hidden).await
    }

    // gather(during_call_hook, route_request) over self.data: the first failure ends both, and what the hook writes stays on the data
    async fn call_steps(
        &self,
        call: &SkillCall<'_>,
        data: &mut JsonMap,
        routed: Routed<'_>,
    ) -> Result<MessagesOutcome, LlmApiFailure> {
        let shared = &self.state.shared;
        let route_type = <&'static str>::from(call.operation.route_type());
        let dispatch: Arc<dyn MessagesDispatch> = Arc::new(SkillDirect {
            calls: Arc::clone(&self.calls),
            state: Arc::clone(&self.state),
            operation: call.operation,
            base: routed.base,
            uploads: Arc::clone(&routed.calls.uploads),
        });
        let agents = AgentRoute {
            services: self.state.jwt_team_authorization.agents.clone(),
            key: Some(call.key.clone()),
            bridge: Arc::clone(&dispatch),
        };
        let generic = Arc::clone(&routed.calls.generic);
        let steps = MessagesCallSteps::new(
            route_type,
            MessagesCallParts {
                dispatch,
                routing: agents.routing(shared, route_type, generic, None),
                read_through: self.state.model_read_through.read_through.clone(),
                mock: self.state.config.sections.mock_testing_params,
                user_model: shared.cli.user_model.clone(),
            },
        );
        let stepped = steps
            .call(
                data.clone(),
                auth_is_proxy_admin(call.key),
                Some(routed.logging),
            )
            .map_err(|error| LlmApiFailure::from(RouteCallError { route_type, error }));
        let during = during_call_hook(
            &shared.proxy_logging,
            data,
            call.key,
            call.operation.hook_call_type(),
        )
        .map_err(LlmApiFailure::from);
        let ((), outcome) = try_join(Box::pin(during), Box::pin(stepped)).await?;
        Ok(outcome)
    }

    async fn failed(&self, failure: LlmApiFailure, key: &UserAPIKeyAuth, held: Held) -> Response {
        let state = &self.state;
        let model_id = held
            .logging
            .as_ref()
            .and_then(|lent| logged_model_id(&lent.lock().unwrap_or_else(PoisonError::into_inner)));
        let call = FailureCall {
            key,
            data: held.data,
            call_id: held.call_id.as_deref(),
            model_id: model_id.as_deref(),
            version: Some(VERSION),
            redactor: &state.executor.redactor,
            notices: &state.proxy_diagnostics.notices,
            timing: state.config.sections.detailed_timing,
            logging: None,
        };
        let answer = handle_llm_api_exception(failure, call, &state.shared.proxy_logging).await;
        let include_call_id = state
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body;
        answer.response(include_call_id)
    }
}
