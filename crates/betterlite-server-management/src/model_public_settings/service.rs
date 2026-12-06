use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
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
    pub user_role: Option<UserRole>,
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PublicGroupsResponse {
    pub message: &'static str,
    pub public_model_groups: Vec<String>,
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsefulLinksResponse {
    pub message: &'static str,
    pub useful_links: IndexMap<String, UsefulLinkValue>,
    pub updated_by: Option<String>,
}

// The in-memory litellm.public_model_groups and litellm.public_model_groups_links values the proxy reads
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Memory {
    pub public_model_groups: Option<Vec<String>>,
    pub useful_links: IndexMap<String, UsefulLinkValue>,
}

pub struct ModelPublicSettings {
    store: Arc<dyn SettingsStore>,
    store_model_in_db: bool,
    memory: RwLock<Memory>,
}

impl ModelPublicSettings {
    #[must_use]
    pub fn new(store: Arc<dyn SettingsStore>, initial: Memory, store_model_in_db: bool) -> Self {
        Self {
            store,
            store_model_in_db,
            memory: RwLock::new(initial),
        }
    }

    #[must_use]
    pub fn memory(&self) -> Memory {
        self.read_memory().clone()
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
        let value = JsonData::Array(groups.iter().cloned().map(JsonData::String).collect());
        self.save_key(PUBLIC_MODEL_GROUPS, value).await?;
        self.write_memory().public_model_groups = Some(groups.clone());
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
        self.save_key(PUBLIC_MODEL_GROUPS_LINKS, links_data(&links))
            .await?;
        self.write_memory().useful_links = links.clone();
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

    fn read_memory(&self) -> RwLockReadGuard<'_, Memory> {
        self.memory.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_memory(&self) -> RwLockWriteGuard<'_, Memory> {
        self.memory.write().unwrap_or_else(PoisonError::into_inner)
    }
}

// LiteLLM compares the role by identity, so only the proxy admin role passes; the text is the enum's value
fn authorize(caller: &Caller) -> Result<(), UpdateError> {
    if caller.user_role == Some(UserRole::ProxyAdmin) {
        return Ok(());
    }
    Err(UpdateError::Forbidden {
        role: caller
            .user_role
            .map_or_else(|| String::from("None"), |role| role.to_string()),
    })
}

fn links_data(links: &IndexMap<String, UsefulLinkValue>) -> JsonData {
    JsonData::Object(
        links
            .iter()
            .map(|(name, link)| (name.clone(), link_data(link)))
            .collect(),
    )
}

fn link_data(link: &UsefulLinkValue) -> JsonData {
    match link {
        UsefulLinkValue::Url(url) => JsonData::String(url.clone()),
        UsefulLinkValue::Entry(fields) => JsonData::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), json_data(value)))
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
                .map(|(name, value)| (name.clone(), json_data(value)))
                .collect(),
        ),
    }
}
