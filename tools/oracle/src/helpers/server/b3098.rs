use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{ALLOW, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, Method, Request};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::ExportRow;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_spend::daily_activity_entities::resolvers::{
    AGENT_RESOLVER, CUSTOMER_RESOLVER, ORGANIZATION_RESOLVER, TAG_RESOLVER,
};
use betterlite_server_spend::daily_activity_entities::testing::user_lookup;
use betterlite_server_spend::daily_activity_export::route::{
    ExportRepositorySource, ExportState, export_routes,
};
use betterlite_server_spend::daily_activity_export::testing::ScriptedRepository;
use betterlite_server_spend::daily_activity_scopes::resolvers::{TEAM_RESOLVER, USER_RESOLVER};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;
use url::form_urlencoded::Serializer;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

// One export request: its method and path, query parameters, caller, database handle and rows.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    method: String,
    path: String,
    #[serde(default)]
    query: BTreeMap<String, String>,
    caller: Option<Caller>,
    connected: Option<bool>,
    #[serde(default)]
    rows: Vec<ExportRow>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    user_id: Option<String>,
    user_role: Option<UserRole>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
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

async fn answer(call: &Call) -> HelperResult {
    let response = app(state_for(call)?)
        .oneshot(request_for(call)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body = body_value(&headers, &bytes)?;
    Ok(json!({
        "status": status,
        "content_type": headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok()),
        "cache_control": headers.get(CACHE_CONTROL).and_then(|value| value.to_str().ok()),
        "content_disposition": headers.get(CONTENT_DISPOSITION).and_then(|value| value.to_str().ok()),
        "allow": headers.get(ALLOW).and_then(|value| value.to_str().ok()),
        "body": body,
    }))
}

// the database handle B8482's mount supplies, and the repository that stands in for B729
fn state_for(call: &Call) -> Result<ExportState, Box<HelperError>> {
    let users = Arc::new(user_lookup().map_err(|error| failure(error.to_string()))?);
    let database = call
        .connected
        .unwrap_or(true)
        .then(|| RoutedStores::writer_only(Arc::new(PostgresStore { pool: None })));
    let rows = call.rows.iter().cloned().map(Ok).collect();
    Ok(ExportState {
        database,
        users,
        repository: ExportRepositorySource::Scripted(Arc::new(ScriptedRepository::new(rows))),
    })
}

fn app(state: ExportState) -> Router {
    [
        USER_RESOLVER,
        TEAM_RESOLVER,
        TAG_RESOLVER,
        ORGANIZATION_RESOLVER,
        CUSTOMER_RESOLVER,
        AGENT_RESOLVER,
    ]
    .into_iter()
    .fold(Router::<ExportState>::new(), |router, resolver| {
        router.merge(export_routes(resolver))
    })
    .with_state(state)
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let method =
        Method::from_bytes(call.method.as_bytes()).map_err(|error| failure(error.to_string()))?;
    let mut builder = Request::builder().method(method).uri(uri_for(call));
    if let Some(caller) = &call.caller {
        builder = builder.extension(auth_context(caller)?);
    }
    builder
        .body(Body::empty())
        .map_err(|error| failure(error.to_string()))
}

fn uri_for(call: &Call) -> String {
    if call.query.is_empty() {
        return call.path.clone();
    }
    let mut serializer = Serializer::new(String::new());
    serializer.extend_pairs(&call.query);
    format!("{}?{}", call.path, serializer.finish())
}

// the key the Python helper's dependency override builds: caller_identity's user_id and user_role
fn auth_context(caller: &Caller) -> Result<AuthContext, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(user_id) = &caller.user_id {
        fields.insert(String::from("user_id"), JsonData::String(user_id.clone()));
    }
    if let Some(role) = caller.user_role {
        fields.insert(
            String::from("user_role"),
            JsonData::String(role.to_string()),
        );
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

// the answer's body: a JSON document as a value, anything else as its text
fn body_value(headers: &HeaderMap, bytes: &[u8]) -> Result<Value, Box<HelperError>> {
    let content_type = headers.get(CONTENT_TYPE);
    if content_type.and_then(|value| value.to_str().ok()) == Some("application/json") {
        return serde_json::from_slice(bytes).map_err(|error| failure(error.to_string()));
    }
    let text = String::from_utf8(bytes.to_vec()).map_err(|error| failure(error.to_string()))?;
    Ok(Value::String(text))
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
