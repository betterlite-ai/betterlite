use betterlite_config::sections::auth_context_sources::DEFAULT_MINIMUM_KEY_LENGTH;
use betterlite_config::sections::key_persistence::{
    DEFAULT_GENERATED_KEY_LENGTH, DISABLE_KEY_NAME_DEFAULT,
};
use betterlite_config::types::Config;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;

use betterlite_server_management::key_policy_fields::KeyClock;

// the pinned settings the generator reads, resolved once at startup from the config sections
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPersistenceSettings {
    pub disable_key_name: bool,
    pub generated_key_length: usize,
    pub minimum_custom_key_length: i64,
    pub store_virtual_keys: bool,
}

impl KeyPersistenceSettings {
    #[must_use]
    pub const fn from_config(config: &Config) -> Self {
        Self {
            disable_key_name: config.sections.key_persistence.disable_key_name,
            generated_key_length: config.sections.key_persistence.generated_key_length,
            minimum_custom_key_length: config
                .sections
                .auth_context_sources
                .minimum_custom_key_length,
            store_virtual_keys: config.sections.key_management_settings.store_virtual_keys,
        }
    }
}

impl Default for KeyPersistenceSettings {
    fn default() -> Self {
        Self {
            disable_key_name: DISABLE_KEY_NAME_DEFAULT,
            generated_key_length: DEFAULT_GENERATED_KEY_LENGTH,
            minimum_custom_key_length: DEFAULT_MINIMUM_KEY_LENGTH,
            store_virtual_keys: false,
        }
    }
}

// Everything the generator reaches: the database, the router data, the injected collaborators and the clock.
pub struct KeyPersistenceState<'state, Database: ?Sized, Cache: ?Sized> {
    pub database: Option<&'state PostgresStore>,
    pub models: Option<&'state ModelRepository<'state>>,
    pub configured: Option<&'state DeploymentCatalog>,
    pub membership: &'state Database,
    pub cache: &'state Cache,
    pub settings: &'state KeyPersistenceSettings,
    pub ports: WritePorts<'state>,
    pub clock: KeyClock<'state>,
}
