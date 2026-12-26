use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::model_public_settings::error::UpdateError;
use betterlite_server_management::model_public_settings::request::UsefulLinkValue;
use betterlite_server_management::model_public_settings::service::{
    Caller, ModelPublicSettings, PublicSettingsCell,
};
use betterlite_server_management::model_public_settings::store::{SettingsStore, StoreError};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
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
    user_role: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
}

// the litellm_settings row a call starts from and the one its save leaves behind
struct FakeStore {
    section: Mutex<Option<JsonData>>,
}

impl FakeStore {
    const fn new(section: Option<JsonData>) -> Self {
        Self {
            section: Mutex::new(section),
        }
    }

    fn section(&self) -> Result<Option<JsonData>, Box<HelperError>> {
        let guard = self
            .section
            .lock()
            .map_err(|_poison| failure(String::from("the section lock is poisoned")))?;
        Ok(guard.clone())
    }
}

#[async_trait]
impl SettingsStore for FakeStore {
    async fn litellm_settings(&self) -> Result<Option<JsonData>, StoreError> {
        let guard = self
            .section
            .lock()
            .map_err(|_poison| StoreError::Disconnected)?;
        Ok(guard.clone())
    }

    async fn save_litellm_settings(&self, value: JsonData) -> Result<(), StoreError> {
        let mut guard = self
            .section
            .lock()
            .map_err(|_poison| StoreError::Disconnected)?;
        *guard = Some(value);
        drop(guard);
        Ok(())
    }
}

// the case compares the reply and the saved row; the module attributes the update also sets are no part of it
impl PublicSettingsCell for FakeStore {
    fn set(&self, _key: &'static str, _value: JsonValue) {}
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        let replies = runtime.block_on(answers(&input.calls))?;
        Ok(json!(replies))
    }
}

async fn answers(calls: &[Call]) -> Result<Vec<Value>, Box<HelperError>> {
    let mut stored = None;
    let mut replies = Vec::with_capacity(calls.len());
    for call in calls {
        if let Some(reset) = &call.stored {
            stored = Some(reset.clone());
        }
        let (rendered, section) = one_call(call, stored).await?;
        replies.push(rendered);
        stored = section;
    }
    Ok(replies)
}

async fn one_call(
    call: &Call,
    stored: Option<JsonData>,
) -> Result<(Value, Option<JsonData>), Box<HelperError>> {
    let fake = Arc::new(FakeStore::new(stored));
    let store = Arc::clone(&fake);
    let overrides = Arc::clone(&fake);
    let settings = ModelPublicSettings::new(store, overrides, call.store_model_in_db);
    let caller = Caller {
        user_role: call.caller.user_role.clone(),
        user_id: call.caller.user_id.clone(),
    };
    let (status, body) = answer(&settings, &caller, call).await?;
    let section = fake.section()?;
    let stored_json = serde_json::to_value(&section).map_err(|error| failure(error.to_string()))?;
    Ok((
        json!({"status": status, "body": body, "stored": stored_json}),
        section,
    ))
}

async fn answer(
    settings: &ModelPublicSettings,
    caller: &Caller,
    call: &Call,
) -> Result<(u16, Value), Box<HelperError>> {
    match call.route {
        Route::PublicGroups => match settings
            .update_public_groups(caller, call.model_groups.clone())
            .await
        {
            Ok(response) => success(&response),
            Err(error) => Ok(failure_answer(&error)),
        },
        Route::UsefulLinks => match settings
            .update_useful_links(caller, call.useful_links.clone())
            .await
        {
            Ok(response) => success(&response),
            Err(error) => Ok(failure_answer(&error)),
        },
    }
}

fn success<T>(response: &T) -> Result<(u16, Value), Box<HelperError>>
where
    T: Serialize,
{
    serde_json::to_value(response)
        .map(|body| (200_u16, body))
        .map_err(|error| failure(error.to_string()))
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
