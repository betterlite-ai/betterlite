use std::io;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Json;
use axum::body::to_bytes;
use axum::response::IntoResponse as _;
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
        let runtime = Builder::new_current_thread().build()?;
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

// A bool on the wire; the newtype keeps struct_excessive_bools off the case input.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(transparent)]
struct Flag(bool);

#[derive(Deserialize)]
pub(crate) struct Input {
    database: Flag,
    row_present: Flag,
    #[serde(default)]
    stored: Value,
    #[serde(default)]
    yaml: UiSettingsDict,
    store_model_in_db: Flag,
    #[serde(default)]
    ptu_env: Option<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    action: Action,
    #[serde(default)]
    body: UiSettingsDict,
    #[serde(default = "default_role")]
    role: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Get,
    Patch,
}

fn default_role() -> String {
    String::from("proxy_admin")
}

struct World {
    state: UiSettingsRoutesState,
    row: Arc<CaseStore>,
    cache: Arc<Recorded>,
    audit: Arc<Recorded>,
}

impl World {
    fn build(input: &Input) -> Result<Self, Box<HelperError>> {
        let mut store = SettingsStore::from(Section::GeneralSettings);
        store.load_yaml(input.yaml.clone());
        let config = Arc::new(SharedSettingsStore::new(store, input.store_model_in_db.0));
        let row = Arc::new(CaseStore::new(&input.stored, input.row_present.0)?);
        let cache = Arc::new(Recorded::default());
        let audit = Arc::new(Recorded::default());
        let store_port: Arc<dyn UiSettingsStore> = Arc::<CaseStore>::clone(&row);
        let config_port: Arc<dyn UiSettingsConfig> = Arc::<SharedSettingsStore>::clone(&config);
        let cache_port: Arc<dyn UiSettingsCache> = Arc::<Recorded>::clone(&cache);
        let audit_port: Arc<dyn UiSettingsAudit> = Arc::<Recorded>::clone(&audit);
        let state = UiSettingsRoutesState {
            store: input.database.0.then_some(store_port),
            config: config_port,
            cache: cache_port,
            audit: audit_port,
            ptu: Arc::new(CasePtu {
                configured: input.ptu_env.is_some(),
                enabled: input.ptu_env.as_deref() == Some("true"),
            }),
        };
        Ok(Self {
            state,
            row,
            cache,
            audit,
        })
    }

    async fn step(&self, step: &Step) -> Result<Value, Box<HelperError>> {
        let (status, body) = match step.action {
            Action::Get => render(get_response(&self.state).await).await?,
            Action::Patch => {
                let caller = PatchCaller {
                    user_role: step.role.clone(),
                    identity: CallerIdentity::default(),
                };
                render(patch_response(&self.state, &caller, &step.body).await).await?
            }
        };
        Ok(json!({
            "status": status,
            "body": body,
            "cache": self.cache.take(),
            "audit": self.audit.take(),
            "stored": self.stored()?,
            "general": json!(self.state.config.general_settings()),
        }))
    }

    fn stored(&self) -> Result<Value, Box<HelperError>> {
        let row = self
            .row
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(text) = row else {
            return Ok(Value::Null);
        };
        let document: Value = serde_json::from_str(&text)?;
        if let Some(inner) = document.as_str() {
            return Ok(serde_json::from_str(inner)?);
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
        .map_err(io::Error::other)?;
    let body = serde_json::from_slice(&bytes)?;
    Ok((status, body))
}

trait RecordedCalls {
    fn take(&self) -> Vec<Value>;
}

struct CaseStore {
    row: Mutex<Option<String>>,
}

impl CaseStore {
    fn new(stored: &Value, present: bool) -> Result<Self, Box<HelperError>> {
        let row = present.then(|| serde_json::to_string(stored)).transpose()?;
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
struct Recorded {
    calls: Mutex<Vec<Value>>,
}

impl RecordedCalls for Recorded {
    fn take(&self) -> Vec<Value> {
        take(&mut *self.calls.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl UiSettingsCache for Recorded {
    async fn store(&self, settings: &UiSettingsDict, ttl: f64) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({"settings": json!(settings), "ttl": ttl}));
    }
}

impl UiSettingsAudit for Recorded {
    fn schedule_patch(
        &self,
        before: &UiSettingsDict,
        after: &UiSettingsDict,
        _caller: &CallerIdentity,
    ) {
        let entry = json!({"before": json!(before), "after": json!(after)});
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}

struct CasePtu {
    configured: bool,
    enabled: bool,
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
