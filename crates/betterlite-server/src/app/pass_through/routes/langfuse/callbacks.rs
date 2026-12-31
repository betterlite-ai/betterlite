use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_core::api::request_principal_metadata::team_callbacks::DefaultTeamSettings;
use betterlite_core::api::request_principal_metadata::{Metadata, PrincipalFacts};
use betterlite_core::api::request_setup_options::callbacks::{
    CallbackSettings, DYNAMIC_PARAM_NAMES,
};
use betterlite_core::api::request_setup_options::error::RequestSetupOptionsError;
use betterlite_core::api::request_setup_options::{
    CallbackVarsDecryption, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::adapters::{
    CallbackError, CallbackVarsAdapter, LoggingSettings, incomplete_destination,
};
use crate::app::callbacks::telemetry::otel_v2_enabled;

pub(super) struct Decryption(DbCipher);

impl CallbackVarsDecryption for Decryption {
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

type Setup = RequestSetupOptions<(), Decryption, BTreeMap<String, String>>;

impl LoggingSettings for Setup {
    fn settings(
        &self,
        principal: &PrincipalFacts,
    ) -> Result<Option<CallbackSettings>, RequestSetupOptionsError> {
        self.dynamic_logging_settings(principal, &mut Vec::new())
    }
}

impl CallbackVarsAdapter<Setup> {
    pub(super) fn from_config(config: &Config, environment: &BTreeMap<String, String>) -> Self {
        let sections = &config.sections;
        let settings = RequestSetupSettings {
            default_team_settings: team_defaults(config),
            callback_disabling: sections.request_setup_options.callback_disabling,
            missing_session_id: sections.request_metadata_safety.missing_session_id.clone(),
            allowed_hosts: sections.provider_url_destination.allowed_hosts.clone(),
            otel_v2_enabled: otel_v2_enabled(environment),
        };
        let cipher = DbCipher {
            settings: config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        };
        Self {
            source: RequestSetupOptions {
                settings,
                decryption: Decryption(cipher),
                environment: environment.clone(),
                session_ids: (),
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
            let (callback_vars, defaults) = match fields.get("callback_vars") {
                Some(ConfigValue::Object(vars)) => (Some(variables(vars)), IndexMap::new()),
                None | Some(ConfigValue::Null) => (None, variables(fields)),
                Some(
                    ConfigValue::Bool(_)
                    | ConfigValue::Number(_)
                    | ConfigValue::Text(_)
                    | ConfigValue::List(_),
                ) => (
                    Some(incomplete_destination(&CallbackError::TeamVariables)),
                    IndexMap::new(),
                ),
            };
            Some(DefaultTeamSettings {
                team_id: team.team_id.clone(),
                callback_vars,
                settings: defaults,
                success_callback: None,
                failure_callback: None,
            })
        })
        .collect()
}

fn variables(fields: &ConfigObject) -> IndexMap<String, SecretString> {
    let mut vars = IndexMap::new();
    for (name, value) in fields {
        if let ConfigValue::Text(text) = value {
            vars.insert(name.clone(), SecretString::from(text.as_str()));
        } else if DYNAMIC_PARAM_NAMES.contains(&name.as_str())
            && !matches!(value, ConfigValue::Null)
        {
            return incomplete_destination(&CallbackError::TeamVariables);
        }
    }
    vars
}
