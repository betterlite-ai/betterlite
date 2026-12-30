mod engine;

use std::future::Future;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use axum::routing::{delete, patch, post};
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::OrganizationMembership;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::member_request_contracts::members::{
    OrganizationMemberAddRequest,
    OrganizationMemberDeleteRequest, // ast-grep-ignore: no-long-names - the LiteLLM delete request type name
    OrganizationMemberUpdateRequest, // ast-grep-ignore: no-long-names - the LiteLLM update request type name
};
use betterlite_server_management::organization_members::error::MemberError;
use betterlite_server_management::organization_members::response::{
    add_response, delete_response, update_response,
};
use betterlite_server_management::organization_members::service::add::add_members;
use betterlite_server_management::organization_members::service::delete::delete_members;
use betterlite_server_management::organization_members::service::update::update_members;
use betterlite_server_management::organization_members::service::{
    AddContext, AddedMembers, DeleteContext, MemberDefaults, UpdateContext,
};
use betterlite_server_management::organization_members::store::postgres::PostgresMemberStore;
use betterlite_server_management::organization_members::store::{
    DeletedMembership, OrganizationMemberStore,
};
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::store::BudgetStore;
use futures_util::future::BoxFuture;
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;

use self::engine::{Engine, Prepared, RouteAccess, RouteBudget, decode, facts, prepare};
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;
use crate::state::shared::routed_stores;

pub(crate) const MEMBER_ADD: &str = "/organization/member_add";
pub(crate) const MEMBER_UPDATE: &str = "/organization/member_update";
pub(crate) const MEMBER_DELETE: &str = "/organization/member_delete";

// the body each route decodes and the response it builds, chosen by the route's own layer
#[derive(Clone, Copy)]
enum MemberEndpoint {
    Add,
    Update,
    Delete,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let stores = routed_stores(state);
    let budget: Option<Arc<dyn BudgetStore>> = stores
        .clone()
        .map(|routed| -> Arc<dyn BudgetStore> { Arc::new(PostgresBudgetStore { stores: routed }) });
    Router::new()
        .route(
            MEMBER_ADD,
            post(member_endpoint).layer(Extension(MemberEndpoint::Add)),
        )
        .route(
            MEMBER_UPDATE,
            patch(member_endpoint).layer(Extension(MemberEndpoint::Update)),
        )
        .route(
            MEMBER_DELETE,
            delete(member_endpoint).layer(Extension(MemberEndpoint::Delete)),
        )
        .with_state(Arc::new(Engine {
            stores,
            budget,
            member_settings: state.config.sections.member_row_write.clone(),
            creation_defaults: Arc::clone(&state.creation_defaults),
            reset: state.config.sections.budget_reset.clone(),
            database: TimeZoneDatabase::from_env(),
        }))
}

#[cfg_attr(test, mutants::skip)]
async fn member_endpoint(
    State(engine): State<Arc<Engine>>,
    Extension(endpoint): Extension<MemberEndpoint>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    match prepare(caller) {
        Ok(prepared) => match endpoint {
            MemberEndpoint::Add => serve_add(&engine, &prepared, &body).await,
            MemberEndpoint::Update => serve_update(&engine, &prepared, &body).await,
            MemberEndpoint::Delete => serve_delete(&engine, &prepared, &body).await,
        },
        Err(response) => *response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn serve_add(engine: &Engine, prepared: &Prepared, body: &[u8]) -> Response {
    match decode(body, OrganizationMemberAddRequest::from_value) {
        Ok(request) => add_response(call_add(engine, prepared, &request).await),
        Err(response) => *response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn serve_update(engine: &Engine, prepared: &Prepared, body: &[u8]) -> Response {
    // ast-grep-ignore: no-long-names - the LiteLLM update request type name
    match decode(body, OrganizationMemberUpdateRequest::from_value) {
        Ok(request) => update_response(call_update(engine, prepared, &request).await),
        Err(response) => *response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn serve_delete(engine: &Engine, prepared: &Prepared, body: &[u8]) -> Response {
    // ast-grep-ignore: no-long-names - the LiteLLM delete request type name
    match decode(body, OrganizationMemberDeleteRequest::from_value) {
        Ok(request) => delete_response(call_delete(engine, prepared, &request).await),
        Err(response) => *response,
    }
}

// every member write goes through LiteLLM's management_endpoint_wrapper with no alert, span or cached key
#[cfg_attr(test, mutants::skip)]
fn wrapped<'call, T, F>(
    prepared: &'call Prepared,
    function_name: &'static str,
    handler: F,
) -> BoxFuture<'call, Result<T, MemberError>>
where
    T: Serialize + Send + Sync + 'call,
    F: Future<Output = Result<T, ManagementFailure<MemberError>>> + Send + 'call,
{
    Box::pin(async move {
        let auth =
            default_management_auth(prepared.principal.source_key.0.as_ref()).map_err(|error| {
                tracing::error!(error = %error, "the organization member caller key cannot be read");
                MemberError::AccessUnavailable
            })?;
        let body_settings = RequestBodySettings::default();
        let limits = ApiLimits::default();
        let effects = NoEffects;
        let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: prepared.principal.source_key.0.as_ref(),
            parent_otel_span: None,
            http_request: None,
        };
        Box::pin(management_endpoint_wrapper(call, deps, handler)).await
    })
}

#[cfg_attr(test, mutants::skip)]
fn failure(error: MemberError) -> ManagementFailure<MemberError> {
    ManagementFailure {
        exception: facts(&error),
        error,
    }
}

// the member store the handler writes through and the org access check over the same pool
struct MemberPorts<'engine> {
    store: Option<PostgresMemberStore<'engine>>,
    access: RouteAccess<'engine>,
}

impl<'engine> MemberPorts<'engine> {
    fn new(engine: &'engine Engine) -> Self {
        Self {
            store: engine.stores.as_ref().map(PostgresMemberStore::new),
            access: RouteAccess {
                store: engine.stores.as_ref().map(|stores| stores.writer.as_ref()),
            },
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn tables(&self) -> Option<&dyn OrganizationMemberStore> {
        self.store
            .as_ref()
            .map(|tables| -> &dyn OrganizationMemberStore { tables })
    }
}

#[cfg_attr(test, mutants::skip)]
async fn call_add(
    engine: &Engine,
    prepared: &Prepared,
    request: &OrganizationMemberAddRequest,
) -> Result<AddedMembers, MemberError> {
    let ports = MemberPorts::new(engine);
    // organization_member_add reads litellm.default_internal_user_params per call, which a stored row sets
    let defaults = MemberDefaults {
        settings: engine.member_settings.clone(),
        params: engine.creation_defaults.users().params,
    };
    wrapped(prepared, "organization_member_add", async move {
        let context = AddContext {
            store: ports.tables(),
            access: &ports.access,
            caller: &prepared.caller,
            defaults: &defaults,
        };
        add_members(&context, request).await.map_err(failure)
    })
    .await
}

#[cfg_attr(test, mutants::skip)]
async fn call_update(
    engine: &Engine,
    prepared: &Prepared,
    request: &OrganizationMemberUpdateRequest, // ast-grep-ignore: no-long-names - the LiteLLM update request type name
) -> Result<OrganizationMembership, MemberError> {
    let caller = Caller::from_principal(&prepared.principal).map_err(|error| {
        tracing::error!(error = %error, "the organization member budget caller cannot be read");
        MemberError::AccessUnavailable
    })?;
    let budget = RouteBudget {
        store: engine.budget.as_deref(),
        caller,
        reset: &engine.reset,
        database: &engine.database,
    };
    let ports = MemberPorts::new(engine);
    wrapped(prepared, "organization_member_update", async move {
        let context = UpdateContext {
            store: ports.tables(),
            access: &ports.access,
            caller: &prepared.caller,
            budget: &budget,
        };
        update_members(&context, request).await.map_err(failure)
    })
    .await
}

// organization_member_delete has no management wrapper: it answers with the removed row
#[cfg_attr(test, mutants::skip)]
async fn call_delete(
    engine: &Engine,
    prepared: &Prepared,
    request: &OrganizationMemberDeleteRequest, // ast-grep-ignore: no-long-names - the LiteLLM delete request type name
) -> Result<DeletedMembership, MemberError> {
    let ports = MemberPorts::new(engine);
    let context = DeleteContext {
        store: ports.tables(),
        access: &ports.access,
        caller: &prepared.caller,
    };
    delete_members(&context, request).await
}
