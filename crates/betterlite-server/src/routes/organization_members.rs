mod engine;

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use axum::routing::{delete, patch, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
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
use jiff::tz::TimeZoneDatabase;

use self::engine::{Engine, Prepared, RouteAccess, RouteBudget, decode, facts, prepare};
use crate::app::spend::cli_writer_store;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

const ADD_PATH: &str = "/organization/member_add";
const UPDATE_PATH: &str = "/organization/member_update";
const DELETE_PATH: &str = "/organization/member_delete";
const ADD_FUNCTION: &str = "organization_member_add";
const UPDATE_FUNCTION: &str = "organization_member_update";

// the body each route decodes and the response it builds, chosen by the route's own layer
#[derive(Clone, Copy)]
enum MemberEndpoint {
    Add,
    Update,
    Delete,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state);
    let budget: Option<Arc<dyn BudgetStore>> = store.as_ref().map(|writer| {
        Arc::new(PostgresBudgetStore::new(Arc::clone(writer))) as Arc<dyn BudgetStore>
    });
    let defaults = MemberDefaults {
        settings: state.config.sections.member_row_write.clone(),
        params: state
            .config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .clone(),
    };
    Router::new()
        .route(
            ADD_PATH,
            post(member_endpoint).layer(Extension(MemberEndpoint::Add)),
        )
        .route(
            UPDATE_PATH,
            patch(member_endpoint).layer(Extension(MemberEndpoint::Update)),
        )
        .route(
            DELETE_PATH,
            delete(member_endpoint).layer(Extension(MemberEndpoint::Delete)),
        )
        .with_state(Arc::new(Engine {
            store,
            budget,
            defaults,
            reset: state.config.sections.budget_reset.clone(),
            database: TimeZoneDatabase::from_env(),
        }))
}

async fn member_endpoint(
    State(engine): State<Arc<Engine>>,
    Extension(endpoint): Extension<MemberEndpoint>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let prepared = match prepare(caller) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    match endpoint {
        MemberEndpoint::Add => serve_add(&engine, &prepared, &body).await,
        MemberEndpoint::Update => serve_update(&engine, &prepared, &body).await,
        MemberEndpoint::Delete => serve_delete(&engine, &prepared, &body).await,
    }
}

async fn serve_add(engine: &Engine, prepared: &Prepared, body: &[u8]) -> Response {
    match decode(body, OrganizationMemberAddRequest::from_value) {
        Ok(request) => add_response(call_add(engine, prepared, &request).await),
        Err(response) => response,
    }
}

async fn serve_update(engine: &Engine, prepared: &Prepared, body: &[u8]) -> Response {
    // ast-grep-ignore: no-long-names - the LiteLLM update request type name
    match decode(body, OrganizationMemberUpdateRequest::from_value) {
        Ok(request) => update_response(call_update(engine, prepared, &request).await),
        Err(response) => response,
    }
}

async fn serve_delete(engine: &Engine, prepared: &Prepared, body: &[u8]) -> Response {
    // ast-grep-ignore: no-long-names - the LiteLLM delete request type name
    match decode(body, OrganizationMemberDeleteRequest::from_value) {
        Ok(request) => delete_response(call_delete(engine, prepared, &request).await),
        Err(response) => response,
    }
}

async fn call_add(
    engine: &Engine,
    prepared: &Prepared,
    request: &OrganizationMemberAddRequest,
) -> Result<AddedMembers, MemberError> {
    let auth = management_auth(prepared)?;
    let store = engine.store.as_deref().map(PostgresMemberStore::new);
    let access = RouteAccess {
        store: engine.store.as_deref(),
    };
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
    let call = ManagementCall {
        function_name: ADD_FUNCTION,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: prepared.source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let wrapped = management_endpoint_wrapper(call, deps, async move {
        let context = AddContext {
            store: store
                .as_ref()
                .map(|tables| tables as &dyn OrganizationMemberStore),
            access: &access,
            caller: &prepared.caller,
            defaults: &engine.defaults,
        };
        add_members(&context, request)
            .await
            .map_err(|error| ManagementFailure {
                exception: facts(&error),
                error,
            })
    });
    Box::pin(wrapped).await
}

async fn call_update(
    engine: &Engine,
    prepared: &Prepared,
    request: &OrganizationMemberUpdateRequest, // ast-grep-ignore: no-long-names - the LiteLLM update request type name
) -> Result<OrganizationMembership, MemberError> {
    let auth = management_auth(prepared)?;
    let caller = match Caller::from_principal(&prepared.principal) {
        Ok(caller) => caller,
        Err(error) => {
            tracing::error!(error = %error, "the organization member budget caller cannot be read");
            return Err(MemberError::AccessUnavailable);
        }
    };
    let budget = RouteBudget {
        store: engine.budget.as_deref(),
        caller,
        reset: &engine.reset,
        database: &engine.database,
    };
    let store = engine.store.as_deref().map(PostgresMemberStore::new);
    let access = RouteAccess {
        store: engine.store.as_deref(),
    };
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
    let call = ManagementCall {
        function_name: UPDATE_FUNCTION,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: prepared.source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let wrapped = management_endpoint_wrapper(call, deps, async move {
        let context = UpdateContext {
            store: store
                .as_ref()
                .map(|tables| tables as &dyn OrganizationMemberStore),
            access: &access,
            caller: &prepared.caller,
            budget: &budget,
        };
        update_members(&context, request)
            .await
            .map_err(|error| ManagementFailure {
                exception: facts(&error),
                error,
            })
    });
    Box::pin(wrapped).await
}

// organization_member_delete has no management wrapper: it answers with the removed row
async fn call_delete(
    engine: &Engine,
    prepared: &Prepared,
    request: &OrganizationMemberDeleteRequest, // ast-grep-ignore: no-long-names - the LiteLLM delete request type name
) -> Result<DeletedMembership, MemberError> {
    let store = engine.store.as_deref().map(PostgresMemberStore::new);
    let access = RouteAccess {
        store: engine.store.as_deref(),
    };
    let context = DeleteContext {
        store: store
            .as_ref()
            .map(|tables| tables as &dyn OrganizationMemberStore),
        access: &access,
        caller: &prepared.caller,
    };
    delete_members(&context, request).await
}

// the wrapper's alert and span read the caller's own key facts
fn management_auth(prepared: &Prepared) -> Result<UserAPIKeyAuth, MemberError> {
    match default_management_auth(prepared.source_key.as_ref()) {
        Ok(auth) => Ok(auth),
        Err(error) => {
            tracing::error!(error = %error, "the organization member caller key cannot be read");
            Err(MemberError::AccessUnavailable)
        }
    }
}
