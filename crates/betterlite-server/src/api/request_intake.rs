mod replay;
pub(crate) mod request;
mod tests;

pub(crate) use replay::{apply_edge_overrides, replay};
use request::{decode_body, request_facts};

use std::convert::Infallible;
use std::fmt::Display;
use std::future::ready;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::{ConnectInfo, FromRequestParts, OriginalUri};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_auth::budget_primitives::carried::carried_metadata;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_intake::error::RequestIntakeError;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestIntakeInput, RequestIntakeResult,
};
use betterlite_logging::logging_service_events::types::{
    ServiceEvent, ServiceLoggerPayload, ServiceType,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use chrono::Utc;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

const METHOD: &str = "POST";
const BUDGET_FIELDS: [&str; 7] = [
    "spend",
    "max_budget",
    "user_spend",
    "user_max_budget",
    "team_spend",
    "team_max_budget",
    "end_user_max_budget",
];
pub(crate) struct IntakeCaller {
    pub(crate) server: Option<Arc<ServerState>>,
    pub(crate) auth: Option<AuthContext>,
    pub(crate) uri: Uri,
    pub(crate) headers: HeaderMap,
    pub(crate) host: Option<String>,
    pub(crate) client_host: Option<String>,
    pub(crate) event_recorder: Option<Arc<IntakeServiceEventRecorder>>,
    pub(crate) tasks: Option<TaskTracker>,
}

pub(crate) type IntakeServiceEventRecorder = dyn Fn(ServiceEvent) + Send + Sync;

impl<S> FromRequestParts<S> for IntakeCaller
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let uri = parts
            .extensions
            .get::<OriginalUri>()
            .map_or_else(|| parts.uri.clone(), |original| original.0.clone());
        let host = parts
            .headers
            .get("host")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        ready(Ok(Self {
            server: parts.extensions.get::<Arc<ServerState>>().cloned(),
            auth: parts.extensions.get::<AuthContext>().cloned(),
            uri,
            headers: parts.headers.clone(),
            host,
            client_host: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(address)| address.ip().to_string()),
            event_recorder: parts
                .extensions
                .get::<Arc<IntakeServiceEventRecorder>>()
                .cloned(),
            tasks: parts.extensions.get::<TaskTracker>().cloned(),
        }))
    }
}

pub(crate) struct IntakeOutcome {
    pub(crate) request: ChatRequest,
    pub(crate) result: RequestIntakeResult,
}

#[derive(Debug)]
pub(crate) struct IntakeFailure {
    pub(crate) status: StatusCode,
    pub(crate) error_type: &'static str,
    pub(crate) param: Option<String>,
    pub(crate) message: String,
}

impl IntakeFailure {
    fn from_intake(error: &RequestIntakeError) -> Self {
        let facts = error.facts();
        Self {
            status: StatusCode::from_u16(facts.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            error_type: facts.error_type,
            param: facts.param,
            message: error.to_string(),
        }
    }

    fn error<E>(status: StatusCode, error_type: &'static str, error: &E) -> Self
    where
        E: Display + ?Sized,
    {
        Self {
            status,
            error_type,
            param: None,
            message: error.to_string(),
        }
    }
}

pub(crate) fn run(
    server: &ServerState,
    caller: &IntakeCaller,
    original: &ChatRequest,
    body: &[u8],
) -> Result<IntakeOutcome, IntakeFailure> {
    let key = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref());
    let data = decode_body(body)?;
    let input = RequestIntakeInput {
        request: request_facts(caller, &data),
        data,
        principal: intake_principal(key)?,
        // the proxy passes the installed LiteLLM version; betterlite has no such string to report
        version: None,
        carried_budget: carried_budget(key)?,
    };
    let result = server
        .request_intake
        .run(input)
        .map_err(|error| IntakeFailure::from_intake(&error))?;
    schedule_service_success(caller, &result);
    Ok(IntakeOutcome {
        request: replay(&result, original)?,
        result,
    })
}

fn schedule_service_success(caller: &IntakeCaller, result: &RequestIntakeResult) {
    let (Some(recorder), Some(tasks)) = (&caller.event_recorder, &caller.tasks) else {
        return;
    };
    let call_id = caller
        .headers
        .get("x-litellm-call-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let event = ServiceEvent {
        call_id,
        payload: ServiceLoggerPayload {
            is_error: false,
            error: None,
            service: ServiceType::ProxyPreCall,
            duration: result.event.duration_seconds,
            call_type: result.event.call_type.to_owned(),
            caller: None,
            event_metadata: None,
        },
        start_time: event_time(result.event.start_time),
        end_time: event_time(result.event.end_time),
    };
    let task_recorder = Arc::clone(recorder);
    let _task = tasks.spawn(async move {
        task_recorder(event);
    });
}

fn event_time(seconds: f64) -> chrono::DateTime<chrono::FixedOffset> {
    let duration = Duration::try_from_secs_f64(seconds).unwrap_or_default();
    let timestamp = UNIX_EPOCH.checked_add(duration).unwrap_or(UNIX_EPOCH);
    chrono::DateTime::<Utc>::from(timestamp).fixed_offset()
}

fn intake_principal(key_record: Option<&UserAPIKeyAuth>) -> Result<IntakePrincipal, IntakeFailure> {
    let Some(auth_key) = key_record else {
        return Ok(IntakePrincipal::default());
    };
    let auth_data = auth_data(auth_key)?;
    let encoded = serde_json::to_vec(&auth_data).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    let mut principal = serde_json::from_slice::<IntakePrincipal>(&encoded).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    // the authentication path already proved this key through the virtual-key record
    principal.via_virtual_key = true;
    Ok(principal)
}

fn auth_data(auth_key: &UserAPIKeyAuth) -> Result<Json, IntakeFailure> {
    let encoded = serde_json::to_vec(auth_key).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    let mut auth_fields = match serde_json::from_slice::<Json>(&encoded).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })? {
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            return Err(IntakeFailure::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_server_error",
                "the authenticated key fields are not an object",
            ));
        }
    };
    // Flattened Decimal adapters reject null; omitted fields use their typed zero/None defaults.
    for field in BUDGET_FIELDS {
        if matches!(auth_fields.get(field), Some(Json::Null)) {
            auth_fields.shift_remove(field);
        }
    }
    Ok(Json::Object(auth_fields))
}

fn carried_budget(
    key_record: Option<&UserAPIKeyAuth>,
) -> Result<IndexMap<String, Json>, IntakeFailure> {
    let Some(auth_key) = key_record else {
        return Ok(IndexMap::new());
    };
    let mut budget = IndexMap::new();
    let carried = carried_metadata(auth_key).map_err(|error| {
        IntakeFailure::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
            &error,
        )
    })?;
    for (name, raw) in carried {
        let value = serde_json::from_str::<Json>(raw.get()).map_err(|error| {
            IntakeFailure::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_server_error",
                &error,
            )
        })?;
        budget.insert(name, value);
    }
    Ok(budget)
}
