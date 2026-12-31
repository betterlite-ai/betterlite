use std::cell::Cell;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::request_principal_metadata::team_callbacks::DefaultTeamSettings;
use betterlite_core::api::request_principal_metadata::{Metadata, PrincipalFacts};
use betterlite_core::api::request_setup_options::callbacks::{
    CallbackSettings, DYNAMIC_PARAM_NAMES,
};
use betterlite_core::api::request_setup_options::{
    CallbackVarsDecryption, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use betterlite_server_passthrough::langfuse_passthrough::SecretPort;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tracing::dispatcher::Dispatch;
use tracing::instrument::WithSubscriber as _;

use super::adapters::{
    CallbackError, CallbackVarsAdapter, LoggingSettings, SecretAdapter, incomplete_destination,
};
use crate::app::callbacks::telemetry::otel_v2_enabled;

struct Decryption(DbCipher);

impl CallbackVarsDecryption for &Decryption {
    fn decrypt(&self, metadata: &Metadata) -> Metadata {
        match self.0.decrypt(&Json::Object(metadata.clone())) {
            Ok(Json::Object(plain)) => plain,
            Ok(Json::Null | Json::Text(_) | Json::Number(_) | Json::Bool(_) | Json::List(_))
            | Err(_) => {
                tracing::warn!("could not decode the stored Langfuse callback metadata");
                metadata.clone()
            }
        }
    }
}

// Only default_team_settings consult the environment. Preserve the literals until selection finishes.
#[derive(Default)]
struct TeamDefaultsUsed(Cell<bool>);

fn is_secret_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

impl EnvironmentLookup for TeamDefaultsUsed {
    fn lookup(&self, _name: &str) -> Option<String> {
        self.0.set(true);
        None
    }
}

pub(super) struct Setup {
    settings: RequestSetupSettings,
    decryption: Decryption,
    pub(super) secrets: Arc<dyn SecretPort>,
}

#[async_trait]
impl LoggingSettings for Setup {
    async fn settings(
        &self,
        principal: &PrincipalFacts,
    ) -> Result<Option<CallbackSettings>, CallbackError> {
        let options = RequestSetupOptions {
            settings: self.settings.clone(),
            session_ids: (),
            decryption: &self.decryption,
            environment: TeamDefaultsUsed::default(),
        };
        let mut found = options
            .dynamic_logging_settings(principal, &mut Vec::new())
            .map_err(CallbackError::Settings)?;
        if options.environment.0.into_inner()
            && let Some(settings) = &mut found
        {
            for value in settings.callback_vars.values_mut() {
                let text = value.expose_secret();
                let name = text.strip_prefix("os.environ/").unwrap_or(text);
                if !is_secret_name(name) {
                    continue;
                }
                // Bare names can be literal credentials. Suppress manager traces on every poll.
                let secret = self
                    .secrets
                    .get_secret(name)
                    .with_subscriber(Dispatch::none())
                    .await
                    .map_err(CallbackError::Secret)?;
                if let Some(resolved) = secret.filter(|item| !item.is_empty()) {
                    *value = SecretString::from(resolved);
                }
            }
        }
        Ok(found)
    }
}

impl CallbackVarsAdapter<Setup> {
    pub(super) fn from_config(config: &Config, secrets: Arc<SecretAdapter>) -> Self {
        let sections = &config.sections;
        let settings = RequestSetupSettings {
            default_team_settings: team_defaults(config),
            callback_disabling: sections.request_setup_options.callback_disabling,
            missing_session_id: sections.request_metadata_safety.missing_session_id.clone(),
            allowed_hosts: sections.provider_url_destination.allowed_hosts.clone(),
            otel_v2_enabled: otel_v2_enabled(&secrets.environment),
        };
        let cipher = DbCipher {
            settings: config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        };
        Self {
            source: Setup {
                settings,
                decryption: Decryption(cipher),
                secrets,
            },
        }
    }
}

// The team creation section resolves team IDs in file order but only retains budget fields.
fn team_defaults(config: &Config) -> Vec<DefaultTeamSettings> {
    let Some(ConfigValue::Object(settings)) = config.document.values.get("litellm_settings") else {
        return Vec::new();
    };
    let Some(ConfigValue::List(teams)) = settings.get("default_team_settings") else {
        return Vec::new();
    };
    teams
        .iter()
        .zip(&config.sections.team_create.default_team_settings)
        .filter_map(|(entry, team)| {
            let ConfigValue::Object(fields) = entry else {
                return None;
            };
            let vars = match fields.get("callback_vars") {
                Some(ConfigValue::Object(nested)) => variables(nested, false),
                None | Some(ConfigValue::Null) => variables(fields, true),
                Some(
                    ConfigValue::Bool(_)
                    | ConfigValue::Number(_)
                    | ConfigValue::Text(_)
                    | ConfigValue::List(_),
                ) => Err(CallbackError::TeamVariables),
            };
            Some(DefaultTeamSettings {
                team_id: team.team_id.clone(),
                callback_vars: Some(vars.unwrap_or_else(|error| incomplete_destination(&error))),
                settings: IndexMap::new(),
                success_callback: None,
                failure_callback: None,
            })
        })
        .collect()
}

pub(super) fn variables(
    fields: &ConfigObject,
    inline: bool,
) -> Result<IndexMap<String, SecretString>, CallbackError> {
    let mut vars = IndexMap::new();
    for (name, value) in fields {
        let field = name.as_str();
        if matches!(field, "team_id" | "success_callback" | "failure_callback") {
            continue;
        }
        if inline && field == "callback_vars" {
            continue;
        }
        if !DYNAMIC_PARAM_NAMES.contains(&field) {
            return Err(CallbackError::Unknown { name: name.clone() });
        }
        if let ConfigValue::Text(text) = value {
            vars.insert(name.clone(), SecretString::from(text.as_str()));
            continue;
        }
        if !valid_control(field, value) {
            return Err(CallbackError::Type { name: name.clone() });
        }
    }
    Ok(vars)
}

// Only strings are secret references. Typed logging controls never supply credentials.
fn valid_control(field: &str, value: &ConfigValue) -> bool {
    match value {
        ConfigValue::Null => true,
        ConfigValue::Bool(_) => field == "turn_off_message_logging",
        ConfigValue::Number(version) if field == "langfuse_prompt_version" => {
            version.as_i128().is_some()
        }
        ConfigValue::Number(_) => matches!(
            field,
            "langsmith_sampling_rate" | "arize_success_sampling_rate" | "arize_error_sampling_rate"
        ),
        ConfigValue::List(items) => {
            field == "litellm_disabled_callbacks"
                && items
                    .iter()
                    .all(|item| matches!(item, ConfigValue::Text(_)))
        }
        ConfigValue::Text(_) | ConfigValue::Object(_) => false,
    }
}
