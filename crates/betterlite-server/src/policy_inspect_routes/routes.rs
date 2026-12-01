use std::future::Future;
use std::pin::Pin;
use std::sync::PoisonError;

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::Uri;
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::model_registration::JsonObject;
use betterlite_policy::context::PolicyMatchContext;
use betterlite_policy::inheritance::resolve_policy_guardrails;
use betterlite_policy::inspection::resolve::resolve_context;
use betterlite_policy::inspection::summary::get_policies_summary;
use betterlite_policy::matcher::get_matching_policies;
use betterlite_policy::records::inspection::{
    PolicyGuardrailsResponse, PolicyInfoResponse, PolicyListResponse, PolicyScopeResponse,
    PolicySummaryItem, PolicyTestResponse,
};
use betterlite_policy::records::resolution::PolicyResolveResponse;
use betterlite_policy::resolver::guardrails::resolve_guardrails_for_context;
use betterlite_policy::validation::lookup::GuardrailRegistry;
use betterlite_policy::validation::types::PolicyValidationResponse;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::model_query::read_query;

use super::PolicyInspectState;
use super::error::{PolicyInspectError, QueryFailure};
use super::request::{decode_match_context, decode_resolve_request, decode_validate_request};

// The five paths LiteLLM's policy endpoints module and policy_resolve_endpoints module serve
pub fn routes<Guardrails, Database>(state: PolicyInspectState<Guardrails, Database>) -> Router
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/policy/validate",
            post(validate_policy::<Guardrails, Database>),
        )
        .route("/policy/list", get(list_policies::<Guardrails, Database>))
        .route(
            "/policy/info/{policy_name}",
            get(policy_info::<Guardrails, Database>),
        )
        .route("/policy/test", post(test_policy::<Guardrails, Database>))
        .route(
            "/policies/resolve",
            post(resolve_policies::<Guardrails, Database>),
        )
        .with_state(state)
}

// B865's wrapper around a /policy handler: no alert, no span and no cached key, as the decorator runs with defaults
fn manage<'handler, R, Call, Fut>(
    caller: Option<Extension<AuthContext>>,
    function_name: &'static str,
    body: Call,
) -> Pin<Box<dyn Future<Output = Result<R, PolicyInspectError>> + Send + 'handler>>
where
    R: Serialize + Send + Sync + 'handler,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send + 'handler,
    Fut: Future<Output = Result<R, PolicyInspectError>> + Send + 'handler,
{
    Box::pin(async move {
        let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
        let auth = default_management_auth(source_key.as_ref())
            .map_err(PolicyInspectError::DefaultAuth)?;
        let limits = ApiLimits::default();
        let body_settings = RequestBodySettings::default();
        let effects = NoEffects;
        let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: source_key.as_ref(),
            parent_otel_span: None,
            http_request: None,
        };
        let body_auth = auth.clone();
        // the wrapper future is past clippy's size limit, so it lives on the heap here
        let wrapped = management_endpoint_wrapper::<
            R,
            PolicyInspectError,
            _,
            NoEffects,
            NoEffects,
            NoEffects,
        >(call, deps, async move {
            body(body_auth).await.map_err(|error| {
                let exception = error.facts();
                ManagementFailure { exception, error }
            })
        });
        Box::pin(wrapped).await
    })
}

async fn validate_policy<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<PolicyValidationResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    let request = decode_validate_request(&body)?;
    manage(caller, "validate_policy", move |_auth| async move {
        tracing::debug!(
            "Validating policy configuration with {} policies",
            request.policies.len()
        );
        let validate_db = state.validator.database.is_some();
        Ok(state
            .validator
            .validate_policy_config(&request.policies, validate_db))
    })
    .await
    .map(Json)
}

async fn list_policies<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<PolicyListResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    manage(caller, "list_policies", move |_auth| async move {
        let policies = state
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let attachments = state
            .attachments
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let summary = get_policies_summary(&policies, &attachments);
        // LiteLLM reads summary keys the summary never sets, so scope and guardrails stay empty
        let items = summary
            .policies
            .into_iter()
            .map(|(name, item)| {
                let summary_item = PolicySummaryItem {
                    inherit: item.inherit,
                    scope: PolicyScopeResponse::default(),
                    guardrails: PolicyGuardrailsResponse::default(),
                    resolved_guardrails: item.resolved_guardrails,
                    inheritance_chain: item.inheritance_chain,
                };
                (name, summary_item)
            })
            .collect();
        Ok(PolicyListResponse {
            policies: items,
            total_count: 0,
        })
    })
    .await
    .map(Json)
}

async fn policy_info<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
    Path(policy_name): Path<String>,
) -> Result<Json<PolicyInfoResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    manage(caller, "get_policy_info", move |_auth| async move {
        let policies = state
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !policies.initialized {
            return Err(PolicyInspectError::NotInitialized);
        }
        let Some(policy) = policies.policies.get(&policy_name) else {
            return Err(PolicyInspectError::PolicyNotFound { policy_name });
        };
        let resolved = resolve_policy_guardrails(&policy_name, &policies.policies, None);
        Ok(PolicyInfoResponse::from_policy(
            &policy_name,
            policy,
            &resolved,
        ))
    })
    .await
    .map(Json)
}

async fn test_policy<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<PolicyTestResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    let context = decode_match_context(&body)?;
    manage(caller, "test_policy_matching", move |_auth| async move {
        let policies = state
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let attachments = state
            .attachments
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !policies.initialized {
            return Ok(PolicyTestResponse {
                context,
                matching_policies: Vec::new(),
                resolved_guardrails: Vec::new(),
                message: Some(PolicyInspectError::NotInitialized.to_string()),
            });
        }
        let matching_policies = get_matching_policies(&context, &attachments, &policies);
        let resolved_guardrails =
            resolve_guardrails_for_context(&context, &policies, &attachments, None);
        Ok(PolicyTestResponse {
            context,
            matching_policies,
            resolved_guardrails,
            message: None,
        })
    })
    .await
    .map(Json)
}

// LiteLLM's resolve route is not wrapped by the management decorator
async fn resolve_policies<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    uri: Uri,
    body: Bytes,
) -> Result<Json<PolicyResolveResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    let request = decode_resolve_request(&body)?;
    let (_, [force_sync]) = read_query(uri.query(), ["force_sync"])
        .map_err(|error| PolicyInspectError::Query(QueryFailure(error)))?;
    let Some(sync) = state.sync.as_ref() else {
        return Err(PolicyInspectError::DbNotConnected);
    };
    if force_sync {
        if let Err(error) = sync.sync_policies().await {
            tracing::error!("Error resolving policies: {error}");
            return Err(PolicyInspectError::Sync(error));
        }
        if let Err(error) = sync.sync_attachments().await {
            tracing::error!("Error resolving policies: {error}");
            return Err(PolicyInspectError::Sync(error));
        }
    }
    let context = PolicyMatchContext {
        team_alias: request.team_alias,
        key_alias: request.key_alias,
        model: request.model,
        tags: request.tags,
    };
    let policies = state
        .policies
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let attachments = state
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Ok(Json(resolve_context(&context, &policies, &attachments)))
}
