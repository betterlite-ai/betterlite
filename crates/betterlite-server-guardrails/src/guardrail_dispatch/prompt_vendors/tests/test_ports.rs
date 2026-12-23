use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use secrecy::SecretString;

pub(super) use crate::guardrail_dispatch::tests::test_ports::ports;

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::ClassPorts;
use crate::guardrail_dispatch::tests::{row, runtime};

struct MapSecrets(BTreeMap<String, String>);

impl SecretLookup for MapSecrets {
    fn get_secret_str(&self, name: &str) -> Option<SecretString> {
        let value = self.0.get(name)?;
        if value.is_empty() {
            return None;
        }
        Some(SecretString::from(value.clone()))
    }
}

fn own_vars(vars: &[(&str, &str)]) -> BTreeMap<String, String> {
    vars.iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(super) fn env_ports(vars: &[(&str, &str)]) -> ClassPorts {
    let mut settings = ports();
    settings.environment = Arc::new(own_vars(vars));
    settings
}

pub(super) fn secret_ports(vars: &[(&str, &str)]) -> ClassPorts {
    let mut settings = env_ports(&[]);
    settings.secrets = Arc::new(MapSecrets(own_vars(vars)));
    settings
}

pub(super) async fn try_live(
    settings: ClassPorts,
    id: &str,
    params: &str,
) -> Result<(LiveGuardrail, GuardrailBase), ClassBuildError> {
    let (held, store) = runtime(settings);
    let installed = held
        .handler()
        .write()
        .await
        .initialize_guardrail(row(id, params), GuardrailDefinitionLocation::Config);
    match installed {
        Err(RegistryError::Class(error)) => return Err(*error),
        other => other.unwrap(),
    };
    let callback = {
        let handler = held.handler().read().await;
        held.registry()
            .get_initialized_guardrail_callback(&handler, &format!("guard-{id}"))
            .unwrap()
    };
    let base = callback.base.clone();
    let live = LiveGuardrail::build(&callback, &store.ports)?;
    Ok((live, base))
}

pub(super) async fn live_with(
    settings: ClassPorts,
    id: &str,
    params: &str,
) -> (LiveGuardrail, GuardrailBase) {
    try_live(settings, id, params).await.unwrap()
}

pub(super) async fn live_vendor(id: &str, params: &str) -> (LiveGuardrail, GuardrailBase) {
    live_with(ports(), id, params).await
}

pub(super) fn key(json: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(json).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn key_map(json: &str) -> UserApiKey {
    serde_json::from_str(json).unwrap()
}

pub(super) fn base_for(name: &str, mode: LitellmParamsMode) -> GuardrailBase {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), false).unwrap();
    base.settings.guardrail_name = Some(name.to_owned());
    base.settings.event_hook = Some(mode);
    base
}

pub(super) fn one_mode(hook: &str) -> LitellmParamsMode {
    LitellmParamsMode::One(hook.to_owned())
}
