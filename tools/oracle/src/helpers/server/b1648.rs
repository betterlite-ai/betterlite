mod input;
mod tests;
mod wire;

use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::response::Response;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::sections::settings::JsonValue;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::env_value_codec::encrypt_env;
use betterlite_server_ops::cyberark_config_routes::testing::Fixture;
use betterlite_server_ops::cyberark_config_routes::{PATH, PROBE_PATH, router};
use serde_json::json;
use tokio::runtime::Builder;
use tower::ServiceExt as _;

use self::input::{Input, Method, RoleName, Step};
use self::wire::answer;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(execute(input))
    }
}

// One case is one fixture: every step sees the state the earlier steps left behind.
async fn execute(input: &Input) -> HelperResult {
    let mut fixture = Fixture::seeded(input.environment.clone(), input.manager);
    if !input.database {
        fixture.state.database = None;
    }
    if let Some(stored) = &input.stored {
        seed(&fixture, &stored.config_value)?;
    }
    initial_statuses(&fixture, input);
    let app = router(fixture.state.clone());
    let mut responses = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        step_statuses(&fixture, step);
        let reply = app
            .clone()
            .oneshot(request_for(step)?)
            .await
            .map_err(|error| failure(error.to_string()))?;
        responses.push(response_answer(reply).await?);
    }
    answer(&fixture, &responses)
}

fn seed(fixture: &Fixture, value: &JsonValue) -> Result<(), Box<HelperError>> {
    let row = match value {
        JsonValue::Object(entries) => {
            let encrypted = encrypt_env(entries, &fixture.state.cipher, None)
                .map_err(|error| failure(error.to_string()))?;
            JsonValue::Object(encrypted)
        }
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_)) => other.clone(),
    };
    *fixture
        .store
        .row
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(row);
    Ok(())
}

fn initial_statuses(fixture: &Fixture, input: &Input) {
    if let Some(status) = input.auth_status {
        fixture.exchange.auth_status.store(status, Ordering::SeqCst);
    }
    if let Some(status) = input.whoami_status {
        fixture.exchange.status.store(status, Ordering::SeqCst);
    }
}

fn step_statuses(fixture: &Fixture, step: &Step) {
    if let Some(status) = step.auth_status {
        fixture.exchange.auth_status.store(status, Ordering::SeqCst);
    }
    if let Some(status) = step.whoami_status {
        fixture.exchange.status.store(status, Ordering::SeqCst);
    }
}

fn request_for(step: &Step) -> Result<Request<Body>, Box<HelperError>> {
    let method = match step.method {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Delete => "DELETE",
    };
    let path = if step.probe { PROBE_PATH } else { PATH };
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .extension(caller(step.role));
    let built = match &step.body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.clone())),
        None => builder.body(Body::empty()),
    };
    built.map_err(|error| failure(error.to_string()))
}

fn caller(role: Option<RoleName>) -> AuthContext {
    let mut context = master_caller();
    context.principal.source_key.0 = None;
    context.principal.roles = vec![role_for(role)];
    context
}

const fn role_for(role: Option<RoleName>) -> Role {
    match role {
        None | Some(RoleName::Admin) => Role::PlatformAdmin,
        Some(RoleName::Viewer) => Role::PlatformViewer,
        Some(RoleName::Member) => Role::TeamMember,
    }
}

async fn response_answer(reply: Response) -> Result<JsonValue, Box<HelperError>> {
    let status = reply.status().as_u16();
    let bytes = to_bytes(reply.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body = if bytes.is_empty() {
        JsonValue::Null
    } else {
        serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?
    };
    Ok(json!({"status": status, "body": body}))
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "Internal".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
