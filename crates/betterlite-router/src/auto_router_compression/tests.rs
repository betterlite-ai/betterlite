#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_initializers::lakera::LakeraArgs;
use betterlite_guardrails::guardrail_registry::callback::{
    CallbackScoping, CallbackSpec, GuardrailCallback,
};
use betterlite_guardrails::guardrail_registry::integrations::compression_kind;
use betterlite_models::model_registration::JsonObject;

use super::Markers;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_catalog::types::Authority;
use crate::deployment_identity::spec::DeploymentSpec;

mod auto_router_compression_policy;

pub(super) fn callback(name: Option<&str>, provider: &str) -> GuardrailCallback {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), true).unwrap();
    base.settings.guardrail_name = name.map(str::to_owned);
    let spec = compression_kind(provider).map_or_else(
        || {
            CallbackSpec::Lakera(LakeraArgs {
                name: name.unwrap_or_default().to_owned(),
                api_base: None,
                api_key: None,
                category_thresholds: None,
                default_on: false,
                timeout: None,
                event_hook: LitellmParamsMode::One("pre_call".to_owned()),
            })
        },
        CallbackSpec::Compression,
    );
    GuardrailCallback {
        base,
        spec,
        scoping: CallbackScoping::default(),
    }
}

pub(super) fn catalog(rows: &[&str]) -> DeploymentCatalog {
    let mut catalog = DeploymentCatalog::default();
    for row in rows {
        catalog.push(DeploymentSpec {
            model_name: "group".to_owned(),
            litellm_params: serde_json::from_str(row).unwrap(),
            model_info: JsonObject::new(),
            extra: JsonObject::new(),
        });
    }
    catalog
}

pub(super) fn markers(catalog: &DeploymentCatalog) -> Markers<'_> {
    Markers {
        catalog,
        aliases: BTreeMap::from([("alias".to_owned(), "group".to_owned())]),
        authority: Authority::default(),
    }
}
