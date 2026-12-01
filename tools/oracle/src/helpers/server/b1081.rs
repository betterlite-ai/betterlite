mod input;
mod ports;
mod processor;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::vector_file_mutation_routes::routes;
use betterlite_server::api::vector_file_mutation_routes::state::VectorFileMutationRoutesState;
use betterlite_server::api::vector_file_routes::processing::ProcessorSettings;
use betterlite_server::api::vector_file_routes::state::VectorFileRoutesState;
use betterlite_server_base::auth_context::AuthContext;
use chrono::Utc;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

use self::input::{Call, Caller};
use self::ports::{Catalog, Grants, Ports, Tables};
use self::processor::{Processor, recorded_calls};

pub(crate) struct Op;

impl Helper for Op {
    type Input = input::Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers: Vec<Value> = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer(call).await?);
            }
            Ok(json!(answers))
        })
    }
}

// one mutation through the six routes, recording the processor data and what the route answered
async fn answer(call: &Call) -> HelperResult {
    let processor = Arc::new(Processor::new(call)?);
    let state = Arc::new(build_state(call, Arc::clone(&processor)));
    let response = routes(state)
        .oneshot(request_for(call)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let headers = response_headers(response.headers());
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    Ok(json!({
        "status": status,
        "body": body,
        "headers": headers,
        "processed": recorded_calls(&processor),
    }))
}

// the read routes' ports with the call's registry, managed-file gate and scripted processor
fn build_state(
    call: &Call,
    processor: Arc<Processor>,
) -> VectorFileMutationRoutesState<Catalog, Grants> {
    let ports = Arc::new(Ports);
    let registry = call.registry.as_ref().map(|stores| {
        Arc::new(VectorStoreRegistry {
            stores: stores.clone(),
            clock: Arc::new(Utc::now),
            credentials: Arc::new(CredentialSnapshot::default()),
        })
    });
    let files = VectorFileRoutesState {
        catalog: None,
        grants: Arc::new(Grants),
        managed_files: None,
        require_managed_files: call.require_managed_files,
        registry,
        database: false,
        cache: Arc::<Ports>::clone(&ports),
        rows: Arc::<Ports>::clone(&ports),
        permissions: Arc::<Ports>::clone(&ports),
        teams: Arc::<Ports>::clone(&ports),
        session_teams: Arc::<Ports>::clone(&ports),
        tables: Arc::new(Tables),
        processing: processor,
        settings: processor_settings(),
    };
    VectorFileMutationRoutesState {
        files: Arc::new(files),
        request_body: Settings::default(),
        limits: ApiLimits::default(),
    }
}

// the proxy-wide defaults every mutation hands B004, model staying None
fn processor_settings() -> ProcessorSettings {
    ProcessorSettings {
        version: Some(String::from("1.105.1")),
        user_api_base: Some(String::from("https://settings.test")),
        user_max_tokens: Some(64),
        user_temperature: Some(0.25),
        user_request_timeout: Some(30.0),
        user_model: Some(String::from("settings-model")),
    }
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let mut builder = Request::builder()
        .method(call.route.method())
        .uri(call.uri());
    for (name, value) in &call.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let payload = match &call.body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(value).map_err(|error| failure(error.to_string()))?)
        }
        None => Body::empty(),
    };
    builder
        .extension(auth_context(&call.caller)?)
        .body(payload)
        .map_err(|error| failure(error.to_string()))
}

// the key the Python helper's dependency override builds: user_id "oracle" unless the call names one
fn auth_context(caller: &Caller) -> Result<AuthContext, Box<HelperError>> {
    let user_id = match &caller.user_id {
        Some(found) => found.clone(),
        None => String::from("oracle"),
    };
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(String::from("user_id"), JsonData::String(user_id));
    if let Some(team_id) = &caller.team_id {
        fields.insert(String::from("team_id"), JsonData::String(team_id.clone()));
    }
    if let Some(metadata) = &caller.metadata {
        fields.insert(String::from("metadata"), JsonData::Object(metadata.clone()));
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map_err(|error| failure(error.to_string()))?;
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .map_err(|error| failure(error.to_string()))?;
    principal.source_key = SourceKey(Some(key));
    Ok(AuthContext { principal })
}

fn response_headers(headers: &HeaderMap) -> Value {
    let mut kept = serde_json::Map::new();
    for (name, value) in headers {
        if matches!(name.as_str(), "content-length" | "date" | "server") {
            continue;
        }
        if let Ok(text) = value.to_str() {
            kept.insert(name.as_str().to_owned(), Value::String(text.to_owned()));
        }
    }
    Value::Object(kept)
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        message,
        status: None,
        error_type: None,
        param: None,
        code: None,
        class: String::from("Internal"),
    })
}
