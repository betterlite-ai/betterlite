use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_reencryption::runner::MigrationRequest;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisSettings;
use secrecy::SecretString;

use super::DatabaseStepError;

pub(super) fn environment_url(
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Option<SecretString> {
    environment
        .get(name)
        .filter(|value| !value.is_empty())
        .map(|value| SecretString::from(value.as_str()))
}

pub(super) fn coordination_settings(
    config: &Config,
) -> Result<CoordinationRedisSettings, DatabaseStepError> {
    let value = json_object(&config.document.values);
    CoordinationRedisSettings::from_config(&value).map_err(|source| DatabaseStepError::Redis {
        source: Box::new(source),
    })
}

fn json_object(fields: &ConfigObject) -> JsonValue {
    JsonValue::Object(
        fields
            .iter()
            .map(|(key, value)| (key.clone(), json_value(value)))
            .collect(),
    )
}

fn json_value(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Null => JsonValue::Null,
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::List(items) => JsonValue::Array(items.iter().map(json_value).collect()),
        ConfigValue::Object(fields) => json_object(fields),
    }
}

pub(super) fn database_cipher(config: &Config) -> DbCipher {
    DbCipher {
        settings: config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(super) const fn migration_request<'keys>(
    config: &'keys Config,
    cipher: &'keys DbCipher,
) -> Option<MigrationRequest<'keys>> {
    let Some(previous_key) = config
        .sections
        .database_reencryption
        .migrate_from_master_key
        .as_ref()
    else {
        return None;
    };
    let Some(master_key) = config.general_settings.master_key.as_ref() else {
        return None;
    };
    Some(MigrationRequest {
        previous_master_key: Some(previous_key),
        master_key: Some(master_key),
        salt_key_is_set: config.sections.database_reencryption.salt_key_is_set,
        cipher,
        max_depth: config.sections.database_reencryption.max_recurse_depth,
    })
}
