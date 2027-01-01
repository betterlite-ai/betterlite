use std::mem;
use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::response::Response;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::daily_activity_contracts::DailyActivityScope;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, NoEffects, management_endpoint_wrapper, no_effect_deps,
};

use super::error::{
    RouteError, RouteKind, finish, internal_failure, management_failure, missing_caller,
    public_failure, render, scope_failure,
};
use super::fold::search_rows;
use super::query::{SEARCH_LIMIT, SearchBounds, limit_value, search_text, validation};
use super::request::{Prepared, prepare};
use super::state::AggregateActivityState;
use crate::daily_activity_common::DailyActivityKeySearchResponse;
use crate::daily_activity_common::scope::resolved_scope;
use crate::daily_activity_entities::agent::AgentScopes;
use crate::daily_activity_entities::{EntityScopeContext, entity_resolver};
use crate::daily_activity_scopes::resolvers::Entity;
use crate::usage_ai_chat::constants::USAGE_TOP_API_KEYS_DEFAULT;

pub(super) async fn search<Agents>(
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
    let search = match search_text(prepared.values.get("search").map(String::as_str)) {
        Ok(text) => text,
        Err(error) => {
            prepared.issues.push(error);
            String::new()
        }
    };
    let bounds = SearchBounds {
        search,
        limit: limit_value(&mut prepared.issues, &prepared.values, &SEARCH_LIMIT),
    };
    if !prepared.issues.is_empty() {
        return validation(mem::take(&mut prepared.issues));
    }
    let inputs = EntityScopeContext {
        auth,
        agents: agents.as_ref(),
        lookup: prepared.lookup,
        database: state.database.clone(),
    };
    Box::pin(wrapped(entity, &inputs, &prepared, &bounds)).await
}

async fn wrapped<Agents>(
    entity: Entity,
    context: &EntityScopeContext<'_, Agents>,
    prepared: &Prepared<'_>,
    bounds: &SearchBounds,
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
        function_name: resolver.operation_names.search,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    // an async block, not an async fn: ManagementFailure is past result_large_err's cap
    let handler = async move {
        report(entity, context, prepared, bounds)
            .await
            .map_err(management_failure)
    };
    let result = management_endpoint_wrapper::<
        DailyActivityKeySearchResponse,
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
    bounds: &SearchBounds,
) -> Result<DailyActivityKeySearchResponse, RouteError>
where
    Agents: AgentScopes,
{
    let resolved = resolved_scope(entity, context, &prepared.query, false)
        .await
        .map_err(|error| scope_failure(RouteKind::Search, error))?;
    let keys = prepared
        .reports
        .as_reports()
        .search_keys(&resolved.scope, &bounds.search, bounds.limit)
        .await
        .map_err(|error| internal_failure(RouteKind::Search, &error))?;
    if keys.is_empty() {
        return Ok(DailyActivityKeySearchResponse {
            api_keys: Vec::new(),
        });
    }
    let scope = scope_with_keys(&resolved.scope, &keys)?;
    let page = prepared
        .reports
        .as_reports()
        .aggregated(&scope, None, false, USAGE_TOP_API_KEYS_DEFAULT)
        .await
        .map_err(public_failure)?;
    let rows =
        search_rows(&keys, &page).map_err(|error| internal_failure(RouteKind::Search, &error))?;
    Ok(DailyActivityKeySearchResponse { api_keys: rows })
}

// replace(resolved.scope, api_keys=keys): the found keys replace whatever key the caller filtered on
fn scope_with_keys(
    scope: &DailyActivityScope,
    keys: &[String],
) -> Result<DailyActivityScope, RouteError> {
    let mut input = scope.as_ref().clone();
    input.api_keys = Some(keys.to_vec());
    DailyActivityScope::try_from(input).map_err(|error| internal_failure(RouteKind::Search, &error))
}
