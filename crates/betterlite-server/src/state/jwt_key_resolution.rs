use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::jwt_key_resolution::ports::{KeyCreator, MappingCache, MappingWrite, NewKey};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;

use crate::key_persistence::input::{ArgsMap, GenerateKeyInput, RequestType, TableName};
use crate::state::shared::Shared;

#[cfg(test)]
mod tests;

// The cache, identity store and key writers the stage reads; the composition root supplies them once it owns the connections.
pub struct Services {
    pub source: Option<Arc<dyn JwtMappingSource>>,
    pub cache: Arc<dyn MappingCache>,
    pub identity: Arc<dyn MasterKeyResolver>,
    pub keys: Arc<dyn KeyCreator>,
    pub mappings: Arc<dyn MappingWrite>,
}

impl fmt::Debug for Services {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Services")
            .field("has_database", &self.source.is_some())
            .finish_non_exhaustive()
    }
}

// The typed litellm_jwtauth values plus the installed ports; until install runs the stage answers not built.
pub struct Slot {
    pub settings: Settings,
    services: Mutex<Option<Arc<Services>>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            settings: config.sections.jwt_settings.clone(),
            services: Mutex::new(None),
        }
    }

    pub fn install(&self, services: Arc<Services>) {
        *self.services.lock().unwrap_or_else(PoisonError::into_inner) = Some(services);
    }

    #[must_use]
    pub fn services(&self) -> Option<Arc<Services>> {
        self.services
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// The B893 request _auto_register_jwt_mapping builds: a key-table insert with the claim in its metadata and no router.
#[must_use]
pub fn generate_input(key: &NewKey<'_>) -> GenerateKeyInput {
    let metadata = BTreeMap::from([
        ("auto_registered".to_owned(), JsonData::Bool(true)),
        (
            "jwt_claim_field".to_owned(),
            JsonData::String(key.metadata_claim_field.to_owned()),
        ),
        (
            "jwt_claim_value".to_owned(),
            JsonData::String(key.metadata_claim_value.to_owned()),
        ),
    ]);
    GenerateKeyInput {
        request_type: RequestType::Key,
        table_name: Some(TableName::Key),
        metadata: ArgsMap(Some(metadata)),
        user_id: key.user_id.map(str::to_owned),
        team_id: key.team_id.map(str::to_owned),
        organization_id: key.organization_id.map(str::to_owned),
        agent_id: key.agent_id.map(str::to_owned),
        ..GenerateKeyInput::default()
    }
}
