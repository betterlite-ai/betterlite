use std::collections::BTreeMap;
use std::fmt::Display;
use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{ConnectInfo, OriginalUri};
use betterlite_auth::budget_primitives::carried::carried_metadata;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{IntakePrincipal, RequestIntakeInput};
use betterlite_core::api::request_setup::input::{ClientAddress, RequestSetupInput};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;
use indexmap::IndexMap;

use super::key::StepKey;
use crate::api::request_intake::IntakeCaller;
use crate::api::request_intake::request::request_facts;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::ports::RequestPreparer;
use crate::state::ServerState;

// UserAPIKeyAuth serializes these as null when unset, and the principal's Decimal adapters refuse null
const NULLABLE_BUDGETS: [&str; 7] = [
    "spend",
    "max_budget",
    "user_spend",
    "user_max_budget",
    "team_spend",
    "team_max_budget",
    "end_user_max_budget",
];
const INTERNAL_STATUS: u16 = 500;

// B1103's add_litellm_data_to_request: the intake slot, then the setup slot, each read on every request
pub(super) struct Preparation {
    pub(super) state: Arc<ServerState>,
}

#[async_trait]
impl RequestPreparer<StepKey> for Preparation {
    async fn prepare(
        &self,
        data: JsonMap,
        request: &Parts,
        key: &StepKey,
        version: Option<&str>,
    ) -> Result<JsonMap, PreCallFailure> {
        let source: RequestData =
            serde_json::from_value(JsonValue::Object(data)).map_err(|error| internal(&error))?;
        let principal = principal(&key.auth)?;
        let mut facts = request_facts(&self.caller(request), &source);
        facts.method = request.method.to_string();
        let client = ClientAddress {
            forwarded_for: facts.headers.get("x-forwarded-for").cloned(),
            client_host: facts.client_host.clone(),
        };
        let input = RequestIntakeInput {
            data: source.clone(),
            request: facts,
            principal: principal.clone(),
            version: version.map(str::to_owned),
            carried_budget: carried_budget(&key.auth)?,
        };
        let intake = self.state.request_intake.run(input).map_err(|error| {
            let stage = error.facts();
            failure(
                error.to_string(),
                stage.error_type,
                stage.param,
                stage.status,
            )
        })?;
        let setup = RequestSetupInput {
            data: intake.data,
            source,
            principal,
            metadata_variable_name: intake.metadata_variable_name,
            client,
        };
        self.setup(setup)
    }
}

impl Preparation {
    // add_litellm_data_to_request's second half, run over the intake's output
    fn setup(&self, input: RequestSetupInput) -> Result<JsonMap, PreCallFailure> {
        let finished = self.state.request_setup.run(input).map_err(|error| {
            let stage = error.facts();
            failure(
                error.to_string(),
                stage.error_type,
                stage.param,
                stage.status,
            )
        })?;
        object(&finished.data)
    }

    // the request facts the intake reads off the HTTP request, as the chat edge's extractor lifts them
    fn caller(&self, request: &Parts) -> IntakeCaller {
        IntakeCaller {
            server: Some(Arc::clone(&self.state)),
            auth: None,
            uri: request
                .extensions
                .get::<OriginalUri>()
                .map_or_else(|| request.uri.clone(), |original| original.0.clone()),
            headers: request.headers.clone(),
            host: request
                .headers
                .get("host")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            client_host: request
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(address)| address.ip().to_string()),
            event_recorder: None,
            tasks: None,
        }
    }
}

// the authenticated key as the intake's typed principal, proved through the virtual-key path
fn principal(auth: &UserAPIKeyAuth) -> Result<IntakePrincipal, PreCallFailure> {
    let JsonValue::Object(mut fields) =
        serde_json::to_value(auth).map_err(|error| internal(&error))?
    else {
        return Err(internal("the authenticated key fields are not an object"));
    };
    fields.retain(|name, value| !(value.is_null() && NULLABLE_BUDGETS.contains(&name.as_str())));
    let mut principal: IntakePrincipal =
        serde_json::from_value(JsonValue::Object(fields)).map_err(|error| internal(&error))?;
    principal.via_virtual_key = true;
    Ok(principal)
}

fn object(data: &RequestData) -> Result<JsonMap, PreCallFailure> {
    match serde_json::to_value(data).map_err(|error| internal(&error))? {
        JsonValue::Object(prepared) => Ok(prepared),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => Err(internal("the prepared request is not an object")),
    }
}

fn carried_budget(auth: &UserAPIKeyAuth) -> Result<IndexMap<String, Json>, PreCallFailure> {
    let mut budget = IndexMap::new();
    for (name, raw) in carried_metadata(auth).map_err(|error| internal(&error))? {
        let value = serde_json::from_str::<Json>(raw.get()).map_err(|error| internal(&error))?;
        budget.insert(name, value);
    }
    Ok(budget)
}

fn internal<E>(error: &E) -> PreCallFailure
where
    E: Display + ?Sized,
{
    failure(
        error.to_string(),
        openai_error_type_for(INTERNAL_STATUS),
        None,
        INTERNAL_STATUS,
    )
}

// a preparation stage reports its status, OpenAI type and param, the way the proxy's handler answers a ProxyException
fn failure(
    message: String,
    error_type: &str,
    param: Option<String>,
    status: u16,
) -> PreCallFailure {
    PreCallFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type.to_owned(),
        param,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}
