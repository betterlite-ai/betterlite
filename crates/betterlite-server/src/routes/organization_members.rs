mod engine;

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use axum::routing::{delete, patch, post};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::OrganizationMembership;
use betterlite_models::decisions::Json as JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::error_body::{AuthenticationFailure, authentication_error};
use betterlite_server_base::management_guards::caller::caller_has_admin_view;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::member_request_contracts::members::{
    OrganizationMemberAddRequest,
    OrganizationMemberDeleteRequest, // ast-grep-ignore: no-long-names - the LiteLLM delete request type name
    OrganizationMemberUpdateRequest, // ast-grep-ignore: no-long-names - the LiteLLM update request type name
};
use betterlite_server_management::organization_members::error::MemberError;
use betterlite_server_management::organization_members::response::{
    add_response, delete_response, internal_error, unprocessable, update_response,
};
use betterlite_server_management::organization_members::service::add::add_members;
use betterlite_server_management::organization_members::service::delete::delete_members;
use betterlite_server_management::organization_members::service::update::update_members;
use betterlite_server_management::organization_members::service::{
    AddContext, AddedMembers, DeleteContext, MemberCaller, MemberDefaults, UpdateContext,
};
use betterlite_server_management::organization_members::store::OrganizationMemberStore;
use betterlite_server_management::organization_members::store::postgres::PostgresMemberStore;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

use self::engine::{Engine, RouteAccess, RouteBudget, facts};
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
        .route(ADD_PATH, post(add))
        .route(UPDATE_PATH, patch(update))
        .route(DELETE_PATH, delete(remove))
        .with_state(Arc::new(Engine {
            store,
            budget,
            defaults,
            reset: state.config.sections.budget_reset.clone(),
            database: TimeZoneDatabase::from_env(),
        }))
}

struct Prepared {
    source_key: Option<UserAPIKeyAuth>,
    principal: Principal,
    caller: MemberCaller,
}

fn prepare(caller: Option<Extension<AuthContext>>) -> Result<Prepared, Response> {
    let Some(Extension(context)) = caller else {
        return Err(authentication_error(&AuthenticationFailure::Missing));
    };
    let principal = context.principal;
    let identity = match caller_identity(&principal) {
        Ok(identity) => identity,
        Err(error) => {
            tracing::error!(error = %error, "the organization member caller cannot be read");
            return Err(internal_error());
        }
    };
    let member = MemberCaller {
        user_id: identity.user_id,
        user_role: identity.user_role,
        admin_view: caller_has_admin_view(&principal),
    };
    let source_key = principal.source_key.0.clone();
    Ok(Prepared {
        source_key,
        principal,
        caller: member,
    })
}

fn decode<T>(
    body: &[u8],
    parse: fn(&JsonValue) -> Result<T, MemberContractError>,
) -> Result<T, Response> {
    let value = match serde_json::from_slice::<JsonValue>(body) {
        Ok(value) => value,
        Err(error) => return Err(unprocessable(&MemberContractError::from(error))),
    };
    parse(&value).map_err(|error| unprocessable(&error))
}

async fn add(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let prepared = match prepare(caller) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let request = match decode(&body, OrganizationMemberAddRequest::from_value) {
        Ok(request) => request,
        Err(response) => return response,
    };
    add_response(call_add(&engine, &prepared, &request).await)
}

async fn update(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let prepared = match prepare(caller) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    // ast-grep-ignore: no-long-names - the LiteLLM update request type name
    let request = match decode(&body, OrganizationMemberUpdateRequest::from_value) {
        Ok(request) => request,
        Err(response) => return response,
    };
    update_response(call_update(&engine, &prepared, &request).await)
}

async fn remove(
    State(engine): State<Arc<Engine>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let prepared = match prepare(caller) {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    // ast-grep-ignore: no-long-names - the LiteLLM delete request type name
    let request = match decode(&body, OrganizationMemberDeleteRequest::from_value) {
        Ok(request) => request,
        Err(response) => return response,
    };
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
    delete_response(delete_members(&context, &request).await)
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
    // ast-grep-ignore: no-long-names - the LiteLLM update request type name
    request: &OrganizationMemberUpdateRequest,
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
