mod input;

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_auth::user_roles::UserRole;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::jwt_mapping_api::cache::JwtMappingCache;
use betterlite_server_management::jwt_mapping_api::fixtures::recording::RecordingCache;
use betterlite_server_management::jwt_mapping_api::fixtures::rows::{
    caller, context_for, fixed_time,
};
use betterlite_server_management::jwt_mapping_api::fixtures::scripted::{
    FailureKind, Operation, ScriptedStore,
};
use betterlite_server_management::jwt_mapping_api::http::{
    CREATE_PATH, DELETE_PATH, INFO_PATH, LIST_PATH, UPDATE_PATH, mount,
};
use betterlite_server_management::jwt_mapping_api::service::JwtMappingState;
use betterlite_server_management::jwt_mapping_api::store::JwtMappingStore;
use betterlite_server_management::jwt_mapping_api::types::JwtMappingRow;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

use self::input::{Call, Input, Route};

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer_for(call).await?);
            }
            Ok(json!(answers))
        })
    }
}

fn seeded_store(call: &Call) -> Option<Arc<ScriptedStore>> {
    call.rows.as_ref().map(|rows| {
        Arc::new(ScriptedStore::with_rows(
            rows.iter().map(mapping_row).collect(),
        ))
    })
}

fn refuse_with_failure(call: &Call, store: Option<&ScriptedStore>) -> Result<(), Box<HelperError>> {
    let Some(name) = &call.failure else {
        return Ok(());
    };
    let operation = operation(name)?;
    let kind = failure_kind(call.failure_kind.as_deref())?;
    let Some(scripted) = store else {
        return Err(failure("a store failure needs seeded rows".to_owned()));
    };
    scripted.set_failing_with(operation, kind);
    Ok(())
}

fn recording_cache(call: &Call) -> Arc<RecordingCache> {
    let recorder = if call.cache_failure {
        RecordingCache::failing()
    } else {
        RecordingCache::new()
    };
    Arc::new(recorder)
}

fn caller_for(call: &Call) -> Result<AuthContext, Box<HelperError>> {
    let role =
        UserRole::from_str(&call.caller.user_role).map_err(|error| failure(error.to_string()))?;
    let auth = caller(&call.caller.user_id, role).map_err(|error| failure(error.to_string()))?;
    Ok(context_for(&auth, &call.caller.user_id))
}

async fn answer_for(call: &Call) -> Result<Value, Box<HelperError>> {
    let caller = caller_for(call)?;
    let store = seeded_store(call);
    refuse_with_failure(call, store.as_deref())?;
    let cache = recording_cache(call);
    let store_port: Option<Arc<dyn JwtMappingStore>> = store
        .as_ref()
        .map(|seeded| -> Arc<dyn JwtMappingStore> { Arc::<ScriptedStore>::clone(seeded) });
    let cache_port: Arc<dyn JwtMappingCache> = Arc::<RecordingCache>::clone(&cache);
    let state = JwtMappingState {
        store: store_port,
        cache: Some(cache_port),
    };
    let request = request(call, caller)?;
    let response = mount(state)
        .oneshot(request)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    let database = match store.as_ref() {
        Some(seeded) => snapshot(&seeded.rows()),
        None => Value::Null,
    };
    let calls = match store.as_ref() {
        Some(seeded) => seeded.events(),
        None => Vec::new(),
    };
    let evictions: Vec<String> = cache.calls().into_iter().flatten().collect();
    Ok(json!({
        "status": status,
        "body": body,
        "database": database,
        "calls": calls,
        "evictions": evictions,
    }))
}

fn operation(name: &str) -> Result<Operation, Box<HelperError>> {
    match name {
        "create" => Ok(Operation::Create),
        "find_unique" => Ok(Operation::FindUnique),
        "update" => Ok(Operation::Update),
        "delete" => Ok(Operation::Delete),
        "find_many" => Ok(Operation::FindMany),
        "count" => Ok(Operation::Count),
        other => Err(failure(format!("unknown store failure {other}"))),
    }
}

fn failure_kind(kind: Option<&str>) -> Result<FailureKind, Box<HelperError>> {
    match kind.unwrap_or("database") {
        "database" => Ok(FailureKind::Database),
        "unique" => Ok(FailureKind::Unique),
        "foreign" => Ok(FailureKind::ForeignKey),
        other => Err(failure(format!("unknown failure kind {other}"))),
    }
}

fn mapping_row(row: &input::Row) -> JwtMappingRow {
    let created_at = row.created_at.unwrap_or_else(|| fixed_time(0));
    JwtMappingRow {
        id: row.id.clone(),
        jwt_issuer: row.jwt_issuer.clone(),
        jwt_claim_name: row.jwt_claim_name.clone(),
        jwt_claim_value: row.jwt_claim_value.clone(),
        token: row.token.clone(),
        description: row.description.clone(),
        is_active: row.is_active,
        created_at,
        updated_at: row.updated_at.unwrap_or(created_at),
        created_by: row.created_by.clone(),
        updated_by: row.updated_by.clone(),
    }
}

fn snapshot(rows: &[JwtMappingRow]) -> Value {
    let mut snapshots = Vec::with_capacity(rows.len());
    for row in rows {
        snapshots.push(json!({
            "jwt_issuer": row.jwt_issuer,
            "jwt_claim_name": row.jwt_claim_name,
            "jwt_claim_value": row.jwt_claim_value,
            "token": row.token,
            "description": row.description,
            "is_active": row.is_active,
            "created_by": row.created_by,
            "updated_by": row.updated_by,
        }));
    }
    Value::Array(snapshots)
}

fn request(call: &Call, caller: AuthContext) -> Result<Request<Body>, Box<HelperError>> {
    let (method, path) = match call.route {
        Route::Create => ("POST", CREATE_PATH),
        Route::Update => ("POST", UPDATE_PATH),
        Route::Delete => ("POST", DELETE_PATH),
        Route::List => ("GET", LIST_PATH),
        Route::Info => ("GET", INFO_PATH),
    };
    let mut uri = path.to_owned();
    if !call.query.is_empty() {
        uri.push('?');
        uri.push_str(&query_string(&call.query));
    }
    let body = match call.route {
        Route::List | Route::Info => Body::empty(),
        Route::Create | Route::Update | Route::Delete => {
            let bytes =
                serde_json::to_vec(&call.body).map_err(|error| failure(error.to_string()))?;
            Body::from(bytes)
        }
    };
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(caller)
        .body(body)
        .map_err(|error| failure(error.to_string()))
}

fn query_string(query: &BTreeMap<String, String>) -> String {
    let mut pairs = Vec::with_capacity(query.len());
    for (name, value) in query {
        pairs.push(format!("{name}={value}"));
    }
    pairs.join("&")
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
