use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use indexmap::IndexMap;
use serde::Serialize;

use super::error::UpdateError;
use super::request::UsefulLinkValue;
use super::store::SettingsStore;

pub const PUBLIC_MODEL_GROUPS: &str = "public_model_groups";
pub const PUBLIC_MODEL_GROUPS_LINKS: &str = "public_model_groups_links";
const PUBLIC_GROUPS_MESSAGE: &str = "Successfully updated public model groups";
const USEFUL_LINKS_MESSAGE: &str = "Successfully updated useful links";

// The facts LiteLLM reads from user_api_key_dict: the role decides access, the user_id lands in updated_by
#[derive(Debug, Clone)]
pub struct Caller {
    pub user_role: Option<String>,
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicGroupsResponse {
    pub message: &'static str,
    pub public_model_groups: Vec<String>,
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsefulLinksResponse {
    pub message: &'static str,
    pub useful_links: IndexMap<String, UsefulLinkValue>,
    pub updated_by: Option<String>,
}

// litellm.public_model_groups and litellm.public_model_groups_links, the one cell the proxy's readers and its database sync share
pub trait PublicSettingsCell: Send + Sync {
    fn set(&self, key: &'static str, value: JsonValue);
}

pub struct ModelPublicSettings {
    store: Arc<dyn SettingsStore>,
    cell: Arc<dyn PublicSettingsCell>,
    store_model_in_db: bool,
}

impl ModelPublicSettings {
    #[must_use]
    pub fn new(
        store: Arc<dyn SettingsStore>,
        cell: Arc<dyn PublicSettingsCell>,
        store_model_in_db: bool,
    ) -> Self {
        Self {
            store,
            cell,
            store_model_in_db,
        }
    }

    // LiteLLM checks the role, then STORE_MODEL_IN_DB, then loads the config and saves it back
    pub async fn update_public_groups(
        &self,
        caller: &Caller,
        groups: Vec<String>,
    ) -> Result<PublicGroupsResponse, UpdateError> {
        authorize(caller)?;
        if !self.store_model_in_db {
            return Err(UpdateError::StoreModelInDbDisabled);
        }
        let value = JsonValue::Array(groups.iter().cloned().map(JsonValue::String).collect());
        self.save_key(PUBLIC_MODEL_GROUPS, json_data(&value))
            .await?;
        self.cell.set(PUBLIC_MODEL_GROUPS, value);
        Ok(PublicGroupsResponse {
            message: PUBLIC_GROUPS_MESSAGE,
            public_model_groups: groups,
            updated_by: caller.user_id.clone(),
        })
    }

    // LiteLLM reads the config, sets the links and saves them, then sets the in-memory value
    pub async fn update_useful_links(
        &self,
        caller: &Caller,
        links: IndexMap<String, UsefulLinkValue>,
    ) -> Result<UsefulLinksResponse, UpdateError> {
        authorize(caller)?;
        let value = links_value(&links);
        self.save_key(PUBLIC_MODEL_GROUPS_LINKS, json_data(&value))
            .await?;
        self.cell.set(PUBLIC_MODEL_GROUPS_LINKS, value);
        Ok(UsefulLinksResponse {
            message: USEFUL_LINKS_MESSAGE,
            useful_links: links,
            updated_by: caller.user_id.clone(),
        })
    }

    async fn save_key(&self, key: &str, value: JsonData) -> Result<(), UpdateError> {
        let mut section = self.section().await?;
        section.insert(key.to_owned(), value);
        self.store
            .save_litellm_settings(JsonData::Object(section))
            .await?;
        Ok(())
    }

    // a missing or null section starts empty, and any other shape is an error LiteLLM reports as a 500
    async fn section(&self) -> Result<BTreeMap<String, JsonData>, UpdateError> {
        match self.store.litellm_settings().await? {
            None | Some(JsonData::Null) => Ok(BTreeMap::new()),
            Some(JsonData::Object(fields)) => Ok(fields),
            Some(
                JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_),
            ) => Err(UpdateError::SectionNotObject),
        }
    }
}

// LiteLLM compares the role by identity, so only the proxy admin role passes; the f-string prints the stored text
fn authorize(caller: &Caller) -> Result<(), UpdateError> {
    if caller.user_role.as_deref() == Some(PROXY_ADMIN_ROLE) {
        return Ok(());
    }
    Err(UpdateError::Forbidden {
        role: caller.user_role.as_deref().unwrap_or("None").to_owned(),
    })
}

fn links_value(links: &IndexMap<String, UsefulLinkValue>) -> JsonValue {
    JsonValue::Object(
        links
            .iter()
            .map(|(name, link)| (name.clone(), link_value(link)))
            .collect(),
    )
}

fn link_value(link: &UsefulLinkValue) -> JsonValue {
    match link {
        UsefulLinkValue::Url(url) => JsonValue::String(url.clone()),
        UsefulLinkValue::Entry(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        ),
    }
}

fn json_data(value: &JsonValue) -> JsonData {
    match value {
        JsonValue::Null => JsonData::Null,
        JsonValue::Bool(flag) => JsonData::Bool(*flag),
        JsonValue::Number(number) => JsonData::Number(number.clone()),
        JsonValue::String(text) => JsonData::String(text.clone()),
        JsonValue::Array(items) => JsonData::Array(items.iter().map(json_data).collect()),
        JsonValue::Object(fields) => JsonData::Object(
            fields
                .iter()
                .map(|(name, entry)| (name.clone(), json_data(entry)))
                .collect(),
        ),
    }
}
