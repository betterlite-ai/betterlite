mod input;
mod processor;
mod world;

use std::collections::BTreeMap;
use std::sync::Arc;

use self::input::{Call, Caller, Input, Route};
use self::processor::{Processor, locked, recorded_value};
use self::world::{Catalog, Grants, NoCache, NoRows, Tables, World};
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::vector_file_routes::processing::ProcessorSettings;
use betterlite_server::api::vector_file_routes::routes;
use betterlite_server::api::vector_file_routes::state::VectorFileRoutesState;
use betterlite_server::auth::auth_identity::AuthContext;
use chrono::Utc;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

type Routes = VectorFileRoutesState<Catalog, Grants>;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers: Vec<Value> = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                let request = request_for(call)?;
                let (state, processor) = build_state(call)?;
                answers.push(answer(state, &processor, request).await?);
            }
            Ok(json!(answers))
        })
    }
}

impl Call {
    fn uri(&self) -> String {
        let prefix = if self.alias { "/v1" } else { "" };
        match self.route {
            Route::List => with_query(
                format!("{prefix}/vector_stores/{}/files", self.vector_store_id),
                &self.query,
            ),
            Route::Retrieve => with_query(
                format!(
                    "{prefix}/vector_stores/{}/files/{}",
                    self.vector_store_id, self.file_id
                ),
                &self.query,
            ),
            Route::Content => with_query(
                format!(
                    "{prefix}/vector_stores/{}/files/{}/content",
                    self.vector_store_id, self.file_id
                ),
                &self.query,
            ),
        }
    }
}

fn with_query(path: String, query: &str) -> String {
    if query.is_empty() {
        return path;
    }
    format!("{path}?{query}")
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let mut builder = Request::builder().method("GET").uri(call.uri());
    for (name, value) in &call.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let payload = match &call.body {
        Some(value) => {
            Body::from(serde_json::to_vec(value).map_err(|error| failure(error.to_string()))?)
        }
        None => Body::empty(),
    };
    builder
        .extension(auth_context(&call.caller)?)
        .body(payload)
        .map_err(|error| failure(error.to_string()))
}

fn auth_context(caller: &Caller) -> Result<AuthContext, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    let user_id = caller
        .user_id
        .clone()
        .unwrap_or_else(|| String::from("oracle"));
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

fn build_state(call: &Call) -> Result<(Arc<Routes>, Arc<Processor>), Box<HelperError>> {
    let processor = Arc::new(Processor::new(call)?);
    let handle = Arc::clone(&processor);
    let permissions: Arc<dyn ObjectPermissionLookup> = Arc::new(World);
    let teams: Arc<dyn TeamLoader> = Arc::new(World);
    let session_teams: Arc<dyn UiSessionTeams> = Arc::new(World);
    let registry = call.registry.as_ref().map(|stores| {
        Arc::new(VectorStoreRegistry {
            stores: stores.clone(),
            clock: Arc::new(Utc::now),
            credentials: Arc::new(CredentialSnapshot::default()),
        })
    });
    let state = VectorFileRoutesState {
        catalog: None,
        grants: Arc::new(Grants),
        managed_files: None,
        require_managed_files: call.require_managed_files,
        registry,
        database: false,
        cache: Arc::new(NoCache),
        rows: Arc::new(NoRows),
        permissions,
        teams,
        session_teams,
        tables: Arc::new(Tables),
        processing: processor,
        settings: settings(),
    };
    Ok((Arc::new(state), handle))
}

async fn answer(state: Arc<Routes>, processor: &Processor, request: Request<Body>) -> HelperResult {
    let response = routes(state)
        .oneshot(request)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let headers = headers_value(response.headers());
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    let processed: Vec<Value> = locked(&processor.calls)
        .iter()
        .map(recorded_value)
        .collect();
    Ok(json!({
        "status": status,
        "body": body,
        "headers": headers,
        "processed": processed,
    }))
}

fn headers_value(headers: &HeaderMap) -> Value {
    let mut values = serde_json::Map::new();
    for (name, value) in headers {
        if matches!(name.as_str(), "content-length" | "date" | "server") {
            continue;
        }
        if let Ok(text) = value.to_str() {
            values.insert(name.as_str().to_owned(), Value::String(text.to_owned()));
        }
    }
    Value::Object(values)
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("Internal"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

fn settings() -> ProcessorSettings {
    ProcessorSettings {
        user_model: Some(String::from("settings-model")),
        user_temperature: Some(0.25),
        user_request_timeout: Some(30.0),
        user_max_tokens: Some(64),
        user_api_base: Some(String::from("https://settings.test")),
        version: Some(String::from("1.105.1")),
    }
}
