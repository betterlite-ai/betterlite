use std::collections::{BTreeMap, BTreeSet};

use betterlite_context::non_default_params::Params;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::rerank_operations::logging;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::state::ServerState;

// The environment plus the resolution inputs every native provider call shares.
pub(super) struct Routing {
    pub(super) environment: BTreeMap<String, String>,
    names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    globals: GlobalCredentials,
}

impl Routing {
    pub(super) fn new(state: &ServerState) -> Self {
        Self {
            environment: environment(state),
            names: state
                .config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            globals: GlobalCredentials::from(&state.config),
        }
    }

    pub(super) fn context<'state>(
        &'state self,
        state: &'state ServerState,
    ) -> ResolutionContext<'state> {
        ResolutionContext {
            catalog: state.shared.bundled_catalog.as_ref(),
            known_model_names: &self.names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: self.globals.clone(),
        }
    }
}

// LiteLLM applies the YAML environment_variables to the process before serving; a null removes the name.
fn environment(state: &ServerState) -> BTreeMap<String, String> {
    let mut environment = state.shared.environment.clone();
    for (name, value) in &state.config.environment_variables {
        match value {
            Some(secret) => {
                environment.insert(name.clone(), secret.expose_secret().to_owned());
            }
            None => {
                environment.remove(name);
            }
        }
    }
    environment
}

pub(super) fn call_logging(
    state: &ServerState,
    call_type: &str,
    model: &str,
) -> Result<LoggingState, LoggingStateError> {
    logging::logging_state(
        &state.executor.redactor,
        call_type,
        model,
        "",
        &IndexMap::new(),
    )
}

pub(super) fn pre_post_env(state: &ServerState) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &state.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    }
}

// The form fields as the optional params the seam maps, through the same JSON shape.
pub(super) fn params(data: &JsonObject) -> Result<Params, serde_json::Error> {
    serde_json::from_value(serde_json::to_value(data)?)
}

pub(super) fn object(params: &Params) -> Result<Object, serde_json::Error> {
    serde_json::from_value(serde_json::to_value(params)?)
}

pub(super) fn has_slug(model: &str, slugs: &[&str]) -> bool {
    model
        .split('/')
        .next()
        .is_some_and(|slug| slugs.contains(&slug))
}
