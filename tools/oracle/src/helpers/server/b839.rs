use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::model_public_settings::error::UpdateError;
use betterlite_server_management::model_public_settings::request::UsefulLinkValue;
use betterlite_server_management::model_public_settings::service::{
    Caller, Memory, ModelPublicSettings,
};
use betterlite_server_management::model_public_settings::store::{SettingsStore, StoreError};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

#[derive(Deserialize)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Deserialize)]
struct Call {
    route: Route,
    caller: InputCaller,
    #[serde(default)]
    store_model_in_db: bool,
    #[serde(default)]
    stored: Option<JsonData>,
    #[serde(default)]
    model_groups: Vec<String>,
    #[serde(default)]
    useful_links: IndexMap<String, UsefulLinkValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Route {
    PublicGroups,
    UsefulLinks,
}

#[derive(Deserialize)]
struct InputCaller {
    #[serde(default)]
    user_role: Option<UserRole>,
    #[serde(default)]
    user_id: Option<String>,
}

// the litellm_settings row a call starts from and the one its save leaves behind
struct FakeStore {
    section: Mutex<Option<JsonData>>,
}

impl FakeStore {
    fn new(section: Option<JsonData>) -> Self {
        Self {
            section: Mutex::new(section),
        }
    }

    fn section(&self) -> Result<Option<JsonData>, Box<HelperError>> {
        self.section
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| failure(String::from("the section lock is poisoned")))
    }
}

#[async_trait]
impl SettingsStore for FakeStore {
    async fn litellm_settings(&self) -> Result<Option<JsonData>, StoreError> {
        self.section
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| StoreError::Disconnected)
    }

    async fn save_litellm_settings(&self, value: JsonData) -> Result<(), StoreError> {
        match self.section.lock() {
            Ok(mut guard) => {
                *guard = Some(value);
                Ok(())
            }
            Err(_) => Err(StoreError::Disconnected),
        }
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut stored = None;
            let mut answers = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                if let Some(reset) = &call.stored {
                    stored = Some(reset.clone());
                }
                let store = Arc::new(FakeStore::new(stored.clone()));
                let settings = ModelPublicSettings::new(
                    Arc::clone(&store),
                    Memory::default(),
                    call.store_model_in_db,
                );
                let caller = Caller {
                    user_role: call.caller.user_role,
                    user_id: call.caller.user_id.clone(),
                };
                let (status, body) = match call.route {
                    Route::PublicGroups => {
                        match settings
                            .update_public_groups(&caller, call.model_groups.clone())
                            .await
                        {
                            Ok(response) => (
                                200_u16,
                                serde_json::to_value(&response)
                                    .map_err(|error| failure(error.to_string()))?,
                            ),
                            Err(error) => failure_answer(&error),
                        }
                    }
                    Route::UsefulLinks => {
                        match settings
                            .update_useful_links(&caller, call.useful_links.clone())
                            .await
                        {
                            Ok(response) => (
                                200_u16,
                                serde_json::to_value(&response)
                                    .map_err(|error| failure(error.to_string()))?,
                            ),
                            Err(error) => failure_answer(&error),
                        }
                    }
                };
                stored = store.section()?;
                answers.push(json!({
                    "status": status,
                    "body": body,
                    "stored": serde_json::to_value(&stored)
                        .map_err(|error| failure(error.to_string()))?,
                }));
            }
            Ok(json!(answers))
        })
    }
}

// the same statuses and bodies the route renders: detail.error for the guards, ProxyException otherwise
fn failure_answer(error: &UpdateError) -> (u16, Value) {
    match error {
        UpdateError::Forbidden { .. } => (403_u16, json!({"detail": {"error": error.to_string()}})),
        UpdateError::StoreModelInDbDisabled => {
            (500_u16, json!({"detail": {"error": error.to_string()}}))
        }
        UpdateError::SectionNotObject | UpdateError::Store(_) => (
            500_u16,
            json!({
                "error": {
                    "message": format!("Error updating public model groups: {error}"),
                    "type": "internal_server_error",
                    "param": null,
                    "code": "500",
                },
            }),
        ),
    }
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
