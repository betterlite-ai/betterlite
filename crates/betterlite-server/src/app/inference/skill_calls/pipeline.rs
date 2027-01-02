mod direct;
mod steps;
mod tests;

use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::de::DeserializeOwned;

use self::steps::Routed;
use super::executors::BLOBS_KEY;
use super::{Blobs, SkillArgs, SkillCalls};
use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::api::response_tail::{header_cost, header_input, header_view};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::json_tail::{JsonAnswer, PipelineError, TailCall, finish_json};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::agents::AgentRoute;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::failure_hook::ports::RequestStatus;
use crate::messages_call::outcome::MessagesOutcome;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::route_hooks::update_request_status;
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CALL_ID: &str = "litellm_call_id";
const NO_STREAM: u16 = 500;

// the response metadata step a direct call stamps its timing with; it fails at startup when the token counter does
type SkillMetadata = Result<Arc<AttemptMetadata>, Arc<RouterCallsError>>;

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
    routing: steps::Routing,
    metadata: SkillMetadata,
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
            routing: AgentRoute::routing,
            metadata: router_metadata(state).map(Arc::new).map_err(Arc::new),
        }
    }

    pub async fn run<Body>(
        &self,
        mut call: SkillCall<'_>,
    ) -> Result<JsonAnswer<Body>, Box<Response>>
    where
        Body: DeserializeOwned,
    {
        let mut held = Held {
            data: JsonMap::new(),
            call_id: None,
            logging: None,
        };
        let blobs = mem::take(&mut call.blobs);
        match Box::pin(self.attempt(&call, blobs, &mut held)).await {
            Ok(answer) => Ok(answer),
            Err(failure) => Err(Box::new(
                Box::pin(self.failed(failure, call.key, held)).await,
            )),
        }
    }

    async fn attempt<Body>(
        &self,
        call: &SkillCall<'_>,
        blobs: Blobs,
        held: &mut Held,
    ) -> Result<JsonAnswer<Body>, LlmApiFailure>
    where
        Body: DeserializeOwned,
    {
        let (output, base) = self.prepared(call, held).await?;
        let PreCallOutput {
            data,
            logging: initial,
        } = output;
        let call_id = initial.litellm_call_id.clone();
        held.data = data;
        held.call_id = Some(call_id.clone());
        let calls = router_calls(&self.state).map_err(|error| {
            LlmApiFailure::from(Raised {
                status: None,
                message: error.to_string(),
            })
        })?;
        let held_files = (!blobs.is_empty() && call.operation == SkillOperation::Create)
            .then(|| calls.uploads.skills.insert(&call_id, blobs));
        if let Some(guard) = &held_files {
            held.data
                .insert(BLOBS_KEY.to_owned(), JsonValue::String(guard.key.clone()));
        }
        let logging = Arc::new(Mutex::new(initial));
        held.logging = Some(Arc::clone(&logging));
        let routed = Routed {
            base,
            logging: &logging,
            calls: &calls,
        };
        let outcome = Box::pin(routed.call_steps(self, call, &mut held.data)).await?;
        let proxy_logging = &self.state.shared.proxy_logging;
        update_request_status(proxy_logging, &call_id, RequestStatus::Success).await;
        self.finished(call, held, outcome).await
    }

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
        let mut answer =
            finish_json::<Body, _>(&tail, &mut held.data, body, hidden.clone()).await?;
        self.logged_headers(call, held, &hidden, &mut answer.headers)?;
        Ok(answer)
    }

    fn logged_headers(
        &self,
        call: &SkillCall<'_>,
        held: &Held,
        hidden: &JsonMap,
        headers: &mut HeaderMap,
    ) -> Result<(), LlmApiFailure> {
        let Some(lent) = &held.logging else {
            return Ok(());
        };
        let view =
            header_view(&lent.lock().unwrap_or_else(PoisonError::into_inner)).map_err(|error| {
                LlmApiFailure::from(Raised {
                    status: None,
                    message: error.to_string(),
                })
            })?;
        let key = KeyHeaderView::from_key(call.key).map_err(PipelineError::from)?;
        let cost = header_cost(hidden, &held.data);
        let mut input = header_input(key, held.call_id.as_deref(), hidden, &held.data, cost);
        input.version = Some(VERSION.to_owned());
        input.logging = Some(view);
        let detailed = self.state.config.sections.detailed_timing;
        for (name, value) in &custom_headers(&input, detailed) {
            if !headers.contains_key(name) {
                headers.insert(name.clone(), value.clone());
            }
        }
        Ok(())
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
