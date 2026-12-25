use std::mem;
use std::panic::Location;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::State,
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::request_body::Settings as BodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_guardrails::custom_code::runtime::ModuleHost;
use betterlite_models::model_registration::JsonObject;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_server_base::{
    auth_context::AuthContext,
    error_body::{denial_response, unauthenticated},
};
use betterlite_server_guardrails::failure_hook::ports::Clock;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use serde::Serialize;
use tokio_util::task::TaskTracker;

use super::agent::{AgentBatch, AgentChat, AgentResponse, chat_body_from_inputs};
use super::apply::{ApplyPoliciesResult, ComplianceGuardrails};
use super::error::ComplianceFailure;
use super::request::{TestPoliciesRequest, decode_test_request};
use crate::request_error_span::exception_facts;

// The server owns B2400 and its diagnostics, and depends on this crate.
pub type ProxyHandler =
    dyn Fn(ComplianceFailure, &'static Location<'static>) -> ProxyException + Send + Sync;

pub struct ComplianceState {
    pub policies: Arc<Mutex<PolicyRegistry>>,
    pub guardrails: Arc<dyn ComplianceGuardrails>,
    pub chat: Arc<dyn AgentChat>,
    pub host: Arc<dyn ModuleHost>,
    pub code_clock: fn() -> Duration,
    pub tracker: TaskTracker,
    pub clock: Arc<dyn Clock>,
    pub handle_exception_on_proxy: Arc<ProxyHandler>,
}

#[derive(Serialize)]
struct Item {
    #[serde(flatten)]
    applied: ApplyPoliciesResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_response: Option<AgentResponse>,
}

#[derive(Serialize)]
struct Batch {
    results: Vec<Item>,
}

pub fn routes(state: ComplianceState) -> Router {
    Router::new()
        .route("/utils/test_policies_and_guardrails", post(test_policies))
        .with_state(Arc::new(state))
}

async fn test_policies(
    State(state): State<Arc<ComplianceState>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(auth)) = caller else {
        return unauthenticated();
    };
    let request = match decode_test_request(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    match Box::pin(managed(&state, &auth.principal, request)).await {
        Ok(batch) => Json(batch).into_response(),
        Err(error) => denial_response(&error),
    }
}

async fn managed(
    state: &ComplianceState,
    principal: &Principal,
    request: TestPoliciesRequest,
) -> Result<Batch, Box<ProxyException>> {
    let key = principal.source_key.0.as_ref();
    let auth = default_management_auth(key).map_err(|source| {
        (state.handle_exception_on_proxy)(
            ComplianceFailure::Auth(Box::new(source)),
            Location::caller(),
        )
    })?;
    let limits = ApiLimits::default();
    let settings = BodySettings::default();
    let mut deps = no_effect_deps(&settings, &limits, &NoEffects, &auth);
    deps.clock = Arc::clone(&state.clock);
    let call = ManagementCall {
        function_name: "test_policies_and_guardrails",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: key,
        parent_otel_span: None,
        http_request: None,
    };
    Box::pin(management_endpoint_wrapper(call, deps, async {
        batch(state, principal, request).await.map_err(|failure| {
            let error = (state.handle_exception_on_proxy)(failure, Location::caller());
            ManagementFailure {
                exception: exception_facts("ProxyException", &error),
                error: Box::new(error),
            }
        })
    }))
    .await
}

async fn batch(
    state: &ComplianceState,
    principal: &Principal,
    mut request: TestPoliciesRequest,
) -> Result<Batch, ComplianceFailure> {
    let agent = AgentBatch::default();
    let mut results = Vec::with_capacity(request.inputs_list.len());
    for inputs in mem::take(&mut request.inputs_list) {
        let mut applied = state.apply_policies(&request, inputs).await;
        let agent_response = if let Some(model) = &request.agent_id {
            let chat = chat_body_from_inputs(&applied.inputs, model, &request.request_data)
                .map_err(ComplianceFailure::Messages)?;
            Some(agent.run(state, principal, chat, &mut applied).await?)
        } else {
            None
        };
        results.push(Item {
            applied,
            agent_response,
        });
    }
    Ok(Batch { results })
}
