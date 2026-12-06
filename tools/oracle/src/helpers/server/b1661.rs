mod fixtures;
mod input;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_auth::sso_resolution::sso_field_env_vars;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_management::env_value_codec::decrypt_env;
use betterlite_server_management::sso_settings_routes::state::{
    ConfigOverlayPort, ConfigOverlayPortError, EnvironmentVariablesStore, SharedRuntimeEnvironment,
    SsoEnvironment, SsoSettingsDatabase, SsoSettingsState, SsoSettingsWriter,
};
use betterlite_server_management::sso_settings_routes::{
    GET_SSO_SETTINGS_PATH, UPDATE_SSO_SETTINGS_PATH, routes,
};
use serde_json::json;
use tokio::runtime::Builder;
use tower::ServiceExt as _;

use self::fixtures::fakes::{
    FakeAudit, FakeEnvironmentVariables, FakeOverlay, FakeSso, StoreModel, cipher,
};
use self::input::{Call, CallKind, ReloadError};

pub(crate) struct Op;

impl Helper for Op {
    type Input = input::Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer(call).await?);
            }
            Ok(json!(answers))
        })
    }
}

struct Seeded {
    state: SsoSettingsState,
    overlay: Arc<dyn ConfigOverlayPort>,
    cipher: Arc<DbCipher>,
    sso: Arc<FakeSso>,
    environment_variables: Arc<FakeEnvironmentVariables>,
    runtime: Arc<SharedRuntimeEnvironment>,
}

fn seeded(call: &Call) -> Result<Seeded, Box<HelperError>> {
    let db_cipher = Arc::new(cipher());
    let runtime = Arc::new(SharedRuntimeEnvironment(Mutex::new(RuntimeEnvironment {
        boot: call.environment.clone(),
        overlay: BTreeMap::new(),
    })));
    let sso = Arc::new(FakeSso::new(seed(&call.sso_settings)?));
    let environment_variables = Arc::new(FakeEnvironmentVariables::new(environment_row(
        &call.environment_variables,
    )?));
    let rows: Arc<dyn SsoSettingsRows> = Arc::clone(&sso);
    let writer: Arc<dyn SsoSettingsWriter> = Arc::clone(&sso);
    let variables: Arc<dyn EnvironmentVariablesStore> = Arc::clone(&environment_variables);
    let database = call.database.then(|| SsoSettingsDatabase {
        rows,
        writer,
        environment_variables: variables,
    });
    let environment: Arc<dyn SsoEnvironment> = Arc::clone(&runtime);
    let state = SsoSettingsState {
        database,
        cipher: Arc::clone(&db_cipher),
        environment,
        audit: Arc::new(FakeAudit),
        store_model_in_db: Arc::new(StoreModel(call.store_model_in_db)),
    };
    let overlay: Arc<dyn ConfigOverlayPort> =
        Arc::new(FakeOverlay(overlay_result(call.reload_error)));
    Ok(Seeded {
        state,
        overlay,
        cipher: db_cipher,
        sso,
        environment_variables,
        runtime,
    })
}

async fn exchanged(seeded: &Seeded, call: &Call) -> Result<(u16, JsonValue), Box<HelperError>> {
    let request = request_for(call)?;
    let response = routes(seeded.state.clone(), Arc::clone(&seeded.overlay))
        .oneshot(request)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body = if bytes.is_empty() {
        JsonValue::Null
    } else {
        serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?
    };
    Ok((status, body))
}

// One call: fresh fakes seeded from the case, the one route request, then their state.
async fn answer(call: &Call) -> HelperResult {
    let setup = seeded(call)?;
    let (status, body) = exchanged(&setup, call).await?;
    let sso_settings = if call.database {
        stored_settings(&setup.sso, &setup.cipher)?
    } else {
        JsonValue::Null
    };
    let stored_variables = if call.database {
        stored_environment_variables(&setup.environment_variables)?
    } else {
        JsonValue::Null
    };
    Ok(json!({
        "status": status,
        "body": body,
        "sso_settings": sso_settings,
        "environment_variables": stored_variables,
        "environment": environment_after(&setup.runtime),
    }))
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let method = match call.request {
        CallKind::Get => "GET",
        CallKind::Patch => "PATCH",
    };
    let path = match call.request {
        CallKind::Get => GET_SSO_SETTINGS_PATH,
        CallKind::Patch => UPDATE_SSO_SETTINGS_PATH,
    };
    let payload = match call.request {
        CallKind::Get => Body::empty(),
        CallKind::Patch => {
            Body::from(serde_json::to_vec(&call.body).map_err(|error| failure(error.to_string()))?)
        }
    };
    Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(payload)
        .map_err(|error| failure(error.to_string()))
}

const fn overlay_result(error: Option<ReloadError>) -> Result<(), ConfigOverlayPortError> {
    match error {
        None => Ok(()),
        Some(ReloadError::DatabaseUnavailable) => Err(ConfigOverlayPortError::DatabaseUnavailable),
        Some(ReloadError::Other) => Err(ConfigOverlayPortError::Reload),
    }
}

fn seed(value: &JsonValue) -> Result<Option<String>, Box<HelperError>> {
    if value.is_null() {
        return Ok(None);
    }
    serde_json::to_string(value)
        .map(Some)
        .map_err(|error| failure(error.to_string()))
}

fn environment_row(value: &JsonValue) -> Result<Option<JsonData>, Box<HelperError>> {
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value::<JsonData>(value.clone())
        .map(Some)
        .map_err(|error| failure(error.to_string()))
}

// The row after the call as a reader sees it: JSON text parsed once more, strings decrypted.
fn stored_settings(sso: &FakeSso, cipher: &DbCipher) -> Result<JsonValue, Box<HelperError>> {
    let Some(raw) = sso.stored() else {
        return Ok(JsonValue::Null);
    };
    let parsed: JsonValue =
        serde_json::from_str(&raw).map_err(|error| failure(error.to_string()))?;
    let settings = match parsed {
        JsonValue::String(text) => {
            serde_json::from_str::<JsonValue>(&text).map_err(|error| failure(error.to_string()))?
        }
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_)) => other,
    };
    match settings {
        JsonValue::Object(entries) => Ok(JsonValue::Object(decrypt_env(&entries, cipher))),
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_)) => Ok(other),
    }
}

fn stored_environment_variables(
    store: &FakeEnvironmentVariables,
) -> Result<JsonValue, Box<HelperError>> {
    let Some(data) = store.stored() else {
        return Ok(JsonValue::Null);
    };
    let value = serde_json::to_value(&data).map_err(|error| failure(error.to_string()))?;
    match value {
        JsonValue::String(text) => {
            serde_json::from_str(&text).map_err(|error| failure(error.to_string()))
        }
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_)) => Ok(other),
    }
}

fn environment_after(runtime: &SharedRuntimeEnvironment) -> BTreeMap<String, String> {
    let names: BTreeSet<&str> = sso_field_env_vars().values().copied().collect();
    runtime
        .snapshot()
        .values
        .into_iter()
        .filter(|(name, _)| names.contains(name.as_str()))
        .collect()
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
