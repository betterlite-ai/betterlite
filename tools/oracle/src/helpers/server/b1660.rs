use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Json;
use axum::body::to_bytes;
use axum::response::IntoResponse;
use betterlite_config::sections::settings::settings_rules::Section;
use betterlite_config::sections::settings::settings_store::SettingsStore;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::ui_settings_routes::config::SharedSettingsStore;
use betterlite_server_management::ui_settings_routes::error::UiSettingsRouteError;
use betterlite_server_management::ui_settings_routes::get::get_response;
use betterlite_server_management::ui_settings_routes::patch::{PatchCaller, patch_response};
use betterlite_server_management::ui_settings_routes::ports::{
    UiSettingsAudit, UiSettingsCache, UiSettingsConfig, UiSettingsStore,
};
use betterlite_server_management::ui_settings_routes::state::UiSettingsRoutesState;
use betterlite_server_management::ui_settings_state::derived::PtuCostFlag;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let world = World::build(input)?;
            let mut answers: Vec<Value> = Vec::with_capacity(input.steps.len());
            for step in &input.steps {
                answers.push(world.step(step).await?);
            }
            Ok(json!(answers))
        })
    }
}

#[derive(Deserialize)]
struct Input {
    database: bool,
    row_present: bool,
    #[serde(default)]
    stored: Value,
    #[serde(default)]
    yaml: UiSettingsDict,
    store_model_in_db: bool,
    #[serde(default)]
    ptu_env: Option<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    action: Action,
    #[serde(default)]
    body: UiSettingsDict,
    #[serde(default = "admin_role")]
    role: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Get,
    Patch,
}

fn admin_role() -> String {
    String::from("proxy_admin")
}

struct World {
    state: UiSettingsRoutesState,
    row: Arc<CaseStore>,
    cache: Arc<CaseCache>,
    audit: Arc<CaseAudit>,
    config: Arc<SharedSettingsStore>,
}

impl World {
    fn build(input: &Input) -> Result<Self, Box<HelperError>> {
        let mut store = SettingsStore::from(Section::GeneralSettings);
        store.load_yaml(input.yaml.clone());
        let config = Arc::new(SharedSettingsStore::new(store, input.store_model_in_db));
        let row = Arc::new(CaseStore::new(&input.stored, input.row_present)?);
        let cache = Arc::new(CaseCache::default());
        let audit = Arc::new(CaseAudit::default());
        let ptu = Arc::new(CasePtu::new(input.ptu_env.as_deref()));
        let store_port: Arc<dyn UiSettingsStore> = Arc::clone(&row);
        let config_port: Arc<dyn UiSettingsConfig> = Arc::clone(&config);
        let cache_port: Arc<dyn UiSettingsCache> = Arc::clone(&cache);
        let audit_port: Arc<dyn UiSettingsAudit> = Arc::clone(&audit);
        let ptu_port: Arc<dyn PtuCostFlag> = ptu;
        let state = UiSettingsRoutesState {
            store: input.database.then_some(store_port),
            config: config_port,
            cache: cache_port,
            audit: audit_port,
            ptu: ptu_port,
        };
        Ok(Self {
            state,
            row,
            cache,
            audit,
            config,
        })
    }

    async fn step(&self, step: &Step) -> Result<Value, Box<HelperError>> {
        let (status, body) = match step.action {
            Action::Get => render(get_response(&self.state).await)?,
            Action::Patch => {
                let caller = PatchCaller {
                    user_role: step.role.clone(),
                    identity: CallerIdentity::default(),
                };
                render(patch_response(&self.state, &caller, &step.body).await)?
            }
        };
        Ok(json!({
            "status": status,
            "body": body,
            "cache": self.take_cache(),
            "audit": self.take_audit(),
            "stored": self.stored()?,
            "general": object(&self.config.general_settings()),
        }))
    }

    fn take_cache(&self) -> Value {
        let calls = std::mem::take(
            &mut *self
                .cache
                .calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut stored: Vec<Value> = Vec::with_capacity(calls.len());
        for (settings, ttl) in calls {
            stored.push(json!({"settings": object(&settings), "ttl": ttl}));
        }
        json!(stored)
    }

    fn take_audit(&self) -> Value {
        let calls = std::mem::take(
            &mut *self
                .audit
                .calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut logged: Vec<Value> = Vec::with_capacity(calls.len());
        for (before, after) in calls {
            logged.push(json!({
                "param": "ui_settings",
                "action": "updated",
                "table": "LiteLLM_UISettings",
                "before": object(&before),
                "after": object(&after),
            }));
        }
        json!(logged)
    }

    fn stored(&self) -> Result<Value, Box<HelperError>> {
        let text = self
            .row
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(text) = text else {
            return Ok(Value::Null);
        };
        let document: Value =
            serde_json::from_str(&text).map_err(|error| failure(error.to_string()))?;
        if let Value::String(inner) = &document {
            return serde_json::from_str(inner).map_err(|error| failure(error.to_string()));
        }
        Ok(document)
    }
}

async fn render<T>(
    result: Result<T, UiSettingsRouteError>,
) -> Result<(u16, Value), Box<HelperError>>
where
    T: Serialize,
{
    let response = match result {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    };
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    Ok((status, body))
}

fn object(settings: &UiSettingsDict) -> Value {
    Value::Object(
        settings
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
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

struct CaseStore {
    row: Mutex<Option<String>>,
}

impl CaseStore {
    fn new(stored: &Value, present: bool) -> Result<Self, Box<HelperError>> {
        let row = if present {
            Some(serde_json::to_string(stored).map_err(|error| failure(error.to_string()))?)
        } else {
            None
        };
        Ok(Self {
            row: Mutex::new(row),
        })
    }
}

#[async_trait]
impl UiSettingsStore for CaseStore {
    async fn stored_ui_settings(&self) -> Result<Option<String>, TableError> {
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn upsert_ui_settings(&self, settings: &str) -> Result<(), TableError> {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(settings.to_owned());
        Ok(())
    }
}

#[derive(Default)]
struct CaseCache {
    calls: Mutex<Vec<(UiSettingsDict, f64)>>,
}

#[async_trait]
impl UiSettingsCache for CaseCache {
    async fn store(&self, settings: &UiSettingsDict, ttl: f64) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((settings.clone(), ttl));
    }
}

#[derive(Default)]
struct CaseAudit {
    calls: Mutex<Vec<(UiSettingsDict, UiSettingsDict)>>,
}

impl UiSettingsAudit for CaseAudit {
    fn schedule_patch(
        &self,
        before: &UiSettingsDict,
        after: &UiSettingsDict,
        _caller: &CallerIdentity,
    ) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((before.clone(), after.clone()));
    }
}

struct CasePtu {
    configured: bool,
    enabled: bool,
}

impl CasePtu {
    fn new(raw: Option<&str>) -> Self {
        Self {
            configured: raw.is_some(),
            enabled: raw == Some("true"),
        }
    }
}

#[async_trait]
impl PtuAttribution for CasePtu {
    async fn enabled(&self) -> bool {
        self.enabled
    }
}

impl PtuCostFlag for CasePtu {
    fn configured(&self) -> bool {
        self.configured
    }
}
