use std::mem;
use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::response::Response;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, NoEffects, management_endpoint_wrapper, no_effect_deps,
};

use super::error::{
    RouteError, RouteKind, finish, management_failure, missing_caller, public_failure, render,
    scope_failure,
};
use super::query::{API_KEY_LIMIT, limit_value, validation};
use super::request::{Prepared, prepare};
use super::state::AggregateActivityState;
use crate::daily_activity_common::scope::resolved_scope;
use crate::daily_activity_entities::agent::AgentScopes;
use crate::daily_activity_entities::{EntityScopeContext, entity_resolver};
use crate::daily_activity_scopes::resolvers::Entity;

pub(super) async fn aggregated<Agents>(
    Extension(agents): Extension<Arc<Agents>>,
    State(state): State<AggregateActivityState>,
    Extension(entity): Extension<Entity>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response
where
    Agents: AgentScopes,
{
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let Some(auth) = context.principal.source_key.0.as_ref() else {
        return render(&missing_caller());
    };
    let mut prepared = match prepare(entity, &state, raw_query.as_deref()) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let limit = limit_value(&mut prepared.issues, &prepared.values, &API_KEY_LIMIT);
    if !prepared.issues.is_empty() {
        return validation(mem::take(&mut prepared.issues));
    }
    let inputs = EntityScopeContext {
        auth,
        agents: agents.as_ref(),
        lookup: prepared.lookup,
        database: state.database.clone(),
    };
    Box::pin(wrapped(entity, &inputs, &prepared, limit)).await
}

async fn wrapped<Agents>(
    entity: Entity,
    context: &EntityScopeContext<'_, Agents>,
    prepared: &Prepared<'_>,
    api_key_limit: i64,
) -> Response
where
    Agents: AgentScopes,
{
    let auth = context.auth;
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let resolver = entity_resolver(entity);
    let call = ManagementCall {
        function_name: resolver.operation_names.aggregated,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    // an async block, not an async fn: ManagementFailure is past result_large_err's cap
    let handler = async move {
        report(entity, context, prepared, api_key_limit)
            .await
            .map_err(management_failure)
    };
    let result = management_endpoint_wrapper::<
        DailySpendPage,
        RouteError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, handler);
    finish(Box::pin(result).await)
}

async fn report<Agents>(
    entity: Entity,
    context: &EntityScopeContext<'_, Agents>,
    prepared: &Prepared<'_>,
    api_key_limit: i64,
) -> Result<DailySpendPage, RouteError>
where
    Agents: AgentScopes,
{
    let resolved = resolved_scope(entity, context, &prepared.query, entity == Entity::User)
        .await
        .map_err(|error| scope_failure(RouteKind::Aggregated, error))?;
    let descriptor = entity_resolver(entity);
    prepared
        .reports
        .as_reports()
        .aggregated(
            &resolved.scope,
            resolved.entity_metadata.as_ref(),
            descriptor.include_entity_breakdown,
            api_key_limit,
        )
        .await
        .map_err(public_failure)
}
