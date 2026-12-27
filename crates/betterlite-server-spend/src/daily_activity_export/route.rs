use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::DailyActivityScope;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, management_endpoint_wrapper, no_effect_deps,
};
use futures_util::StreamExt as _;

use crate::daily_activity_common::dependencies::{
    DailyActivityDependencies, daily_activity_dependencies,
};
use crate::daily_activity_common::scope::resolved_scope;
use crate::daily_activity_entities::agent::AgentScopes;
use crate::daily_activity_entities::query::EntityQueryParams;
#[cfg(any(test, feature = "testing"))]
use crate::daily_activity_entities::testing::DisabledAgents;
use crate::daily_activity_entities::{EntityScopeContext, parse_entity_query};
use crate::daily_activity_scopes::resolvers::{Entity, EntityScopeResolver};

use super::EXPORT_MAX_ROWS;
use super::error::ExportError;
use super::query::{self, ExportRequest};
use super::stream::{ExportRepository, PostgresExportRepository, chunks};

mod headers;
mod replies;

// The export reads its rows from the shared database repository, or from a stub under the testing feature.
#[derive(Clone)]
pub enum ExportRepositorySource {
    Database,
    #[cfg(any(test, feature = "testing"))]
    Scripted(Arc<dyn ExportRepository>),
}

// The route inputs B8482 hands the spend area's mount: prisma_client.db and the user lookup the resolvers read.
#[derive(Clone)]
pub struct ExportState {
    pub database: Option<RoutedStores>,
    pub users: Arc<UserLookup>,
    pub repository: ExportRepositorySource,
}

#[cfg(any(test, feature = "testing"))]
pub fn export_routes(resolver: EntityScopeResolver) -> Router<ExportState> {
    export_paths::<DisabledAgents>(resolver.route_prefixes)
        .layer(Extension(resolver))
        .layer(Extension(Arc::new(DisabledAgents)))
}

// One GET, plus a HEAD and every other method answering 405 like FastAPI does, for every prefix of one resolver.
pub(crate) fn export_paths<Agents>(prefixes: &[&str]) -> Router<ExportState>
where
    Agents: AgentScopes,
{
    let mut router = Router::new();
    for prefix in prefixes {
        let path = format!("{prefix}/daily/activity/export");
        let methods = get(export::<Agents>)
            .head(replies::method_not_allowed)
            .fallback(replies::method_not_allowed);
        router = router.route(&path, methods);
    }
    router
}

async fn export<Agents>(
    Extension(agents): Extension<Arc<Agents>>,
    State(state): State<ExportState>,
    Extension(resolver): Extension<EntityScopeResolver>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response
where
    Agents: AgentScopes,
{
    let decoded = query::decode(resolver.entity, raw_query.as_deref());
    let Some(Extension(context)) = caller else {
        return replies::no_credentials();
    };
    let auth = match caller_key(&context.principal) {
        Ok(auth) => auth,
        Err(error) => return ExportError::Http(500, error.to_string()).into_response(),
    };
    let Some(database) = state.database.as_ref() else {
        return replies::database_not_connected();
    };
    let dependencies =
        match daily_activity_dependencies(Some(database), Arc::new(SpendLogHistory::default())) {
            Ok(dependencies) => dependencies,
            Err(error) => {
                let status = error.status_code().as_u16();
                return ExportError::Http(status, error.to_string()).into_response();
            }
        };
    let request = match decoded {
        Ok(request) => request,
        Err(issues) => return replies::validation(issues),
    };
    let call = ExportCall {
        context: EntityScopeContext {
            auth: &auth,
            lookup: &state.users,
            database: state.database,
            agents: agents.as_ref(),
        },
        source: state.repository,
        resolver,
        dependencies,
        request,
    };
    Box::pin(wrapped(call)).await
}

struct ExportCall<'caller, Agents> {
    context: EntityScopeContext<'caller, Agents>,
    source: ExportRepositorySource,
    resolver: EntityScopeResolver,
    dependencies: DailyActivityDependencies,
    request: ExportRequest,
}

// The wrapper sees the response before the body streams. A later failure never reaches it.
async fn wrapped<Agents>(call: ExportCall<'_, Agents>) -> Response
where
    Agents: AgentScopes,
{
    let auth = call.context.auth;
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let management_call = ManagementCall {
        function_name: "export",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    let mut response: Option<Response> = None;
    let handler = async {
        let answer = export_response(call).await;
        response = Some(answer.map_err(management_failure)?);
        Ok(())
    };
    let result = management_endpoint_wrapper::<(), ExportError, _, NoEffects, NoEffects, NoEffects>(
        management_call,
        deps,
        handler,
    );
    match Box::pin(result).await {
        Ok(()) => response.unwrap_or_else(|| {
            ExportError::Failed("the export handler produced no response".to_owned())
                .into_response()
        }),
        Err(error) => error.into_response(),
    }
}

// The failure @management_endpoint_wrapper logs: the HTTPException facts the error carries.
fn management_failure(error: ExportError) -> ManagementFailure<ExportError> {
    ManagementFailure {
        exception: failure_facts(
            "HTTPException",
            error.to_string(),
            Some(error.status_code()),
        ),
        error,
    }
}

// The handler's own work, inside the try: the scope, the first row and the response before the body streams.
async fn export_response<Agents>(call: ExportCall<'_, Agents>) -> Result<Response, ExportError>
where
    Agents: AgentScopes,
{
    let ExportCall {
        context,
        source,
        resolver,
        dependencies,
        request,
    } = call;
    let scope = export_scope(resolver.entity, &context, &request.params).await?;
    let repository: Arc<dyn ExportRepository> = match source {
        ExportRepositorySource::Database => Arc::new(PostgresExportRepository { dependencies }),
        #[cfg(any(test, feature = "testing"))]
        ExportRepositorySource::Scripted(scripted) => scripted,
    };
    let mut rows = repository.export_rows(scope.clone(), request.export_type);
    let first = match rows.next().await {
        Some(Ok(row)) => Some(row),
        Some(Err(failure)) => return Err(ExportError::Failed(failure.message)),
        None => None,
    };
    let response_headers = headers::export_headers(
        resolver.entity,
        &scope,
        request.export_type,
        request.file_format,
    )?;
    let body = Body::from_stream(chunks(request.file_format, first, rows, EXPORT_MAX_ROWS));
    let mut response = Response::new(body);
    response.headers_mut().extend(response_headers);
    Ok(response)
}

async fn export_scope<Agents>(
    entity: Entity,
    context: &EntityScopeContext<'_, Agents>,
    params: &EntityQueryParams,
) -> Result<DailyActivityScope, ExportError>
where
    Agents: AgentScopes,
{
    let query = parse_entity_query(params.clone());
    resolved_scope(entity, context, &query, false)
        .await
        .map(|resolved| resolved.scope)
        .map_err(ExportError::from_scope)
}

// user_api_key_dict, rebuilt from B003's principal when the auth layer did not keep the key on it.
fn caller_key(principal: &Principal) -> Result<UserAPIKeyAuth, CallerKeyError> {
    if let Some(key) = principal.source_key.0.as_ref() {
        return Ok(key.clone());
    }
    let identity = caller_identity(principal)?;
    let mut fields = BTreeMap::new();
    if let Some(user_id) = identity.user_id {
        fields.insert("user_id".to_owned(), JsonData::String(user_id));
    }
    if let Some(role) = identity.user_role {
        fields.insert("user_role".to_owned(), JsonData::String(role));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(CallerKeyError::Key)
}

#[derive(Debug, thiserror::Error)]
enum CallerKeyError {
    #[error(transparent)]
    Identity(#[from] serde_json::Error),
    #[error(transparent)]
    Key(#[from] AuthError),
}
