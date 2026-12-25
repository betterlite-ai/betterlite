use std::future::Future;
use std::pin::Pin;

use axum::Extension;
use axum::Router;
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::model_registration::JsonObject;
use betterlite_policy::validation::lookup::GuardrailRegistry;
use serde::Serialize;

use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};

use super::PolicyInspectState;
use super::error::PolicyInspectError;

mod info;
mod list;
mod policy_test;
mod resolve;
mod validate;

// The five paths LiteLLM's policy endpoints module and policy_resolve_endpoints module serve
pub fn routes<Guardrails, Database>(state: PolicyInspectState<Guardrails, Database>) -> Router
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/policy/validate",
            post(validate::validate_policy::<Guardrails, Database>),
        )
        .route(
            "/policy/list",
            get(list::list_policies::<Guardrails, Database>),
        )
        .route(
            "/policy/info/{policy_name}",
            get(info::policy_info::<Guardrails, Database>),
        )
        .route(
            "/policy/test",
            post(policy_test::test_policy::<Guardrails, Database>),
        )
        .route(
            "/policies/resolve",
            post(resolve::resolve_policies::<Guardrails, Database>),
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
