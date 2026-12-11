#![cfg(any(test, feature = "testing"))]

#[path = "catalog.rs"]
mod catalog;
#[path = "services.rs"]
mod services;
#[path = "transport.rs"]
mod transport;

use self::transport::{Limiter, Transport};
use super::predict::host::{Capacity, PredictionHost};
use super::requests::RequestsState;
use super::router;
use axum::Router;
use betterlite_anthropic::{
    cache_aware_routing::{deployment::PredictionDeployment, services::PredictionServices},
    count_tokens::handler::AnthropicCountTokensHandler,
    credentials::AnthropicSettings,
};
use betterlite_auth::{
    auth_model_patterns::{decision::ModelAccessContext, pattern::UnresolvedProviderInference},
    auth_request_models::catalog::{DeploymentRecord, ModelCatalog},
    entity_model_access::resolved::ResolvedDeps,
};
use betterlite_core::cost::prompt_cache_scenarios::prompt_cache_prediction::{
    CallbackKind, LoggerTransforms, RequestHook,
};
use betterlite_models::{
    catalog::ModelCatalog as Prices, json_provider_registry::JSONProviderRegistry,
    model_registration::JsonObject, provider_defaults_a::policies::ProviderPolicies,
    provider_defaults_b::globals::GlobalCredentials, resolution::ResolutionContext,
};
use betterlite_models::{decisions::Json, price_lookup::PricedModel};
use chrono::DateTime;
use jiff::tz::TimeZoneDatabase;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(test)]
pub(crate) const PROMPT: &str = r#"{"max_tokens":10,"messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}"#;

#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Ready,
    NoRouter,
    NoLimiter,
    Transform,
    OtherTeam,
    SameId,
}

pub(crate) struct Fixture {
    pub(crate) mode: Mode,
    pub(crate) price: Option<PricedModel>,
    pub(crate) limiter: Limiter,
    counter: AnthropicCountTokensHandler<Transport>,
    params: JsonObject,
    current: JsonObject,
    candidate: JsonObject,
    settings: AnthropicSettings,
    catalog: Prices,
    names: BTreeSet<String>,
    aliases: BTreeMap<String, String>,
}

impl Default for Fixture {
    fn default() -> Self {
        Self::from(Mode::Ready)
    }
}

impl From<Mode> for Fixture {
    fn from(value: Mode) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let params = [
            ("model", "anthropic/claude-test"),
            ("api_key", "sk-ant-api03-fixture"),
        ]
        .into_iter()
        .map(|(name, text)| (name.to_owned(), Json::Text(text.to_owned())))
        .collect();
        let [current, candidate] = ["current", "candidate"]
            .map(|id| JsonObject::from_iter([("id".to_owned(), Json::Text(id.to_owned()))]));
        Self {
            mode: value,
            price: None,
            limiter: Limiter {
                events: Arc::clone(&events),
                deny: false,
            },
            counter: AnthropicCountTokensHandler {
                transport: Transport {
                    events: Arc::clone(&events),
                },
                request_timeout: Duration::from_secs(5),
                beta_version: String::new(),
            },
            params,
            current,
            candidate,
            settings: AnthropicSettings {
                api_key: None,
                auth_token: None,
                api_base: "https://api.anthropic.com".to_owned(),
                use_bearer_for_custom_base: false,
                anthropic_version: "2023-06-01".to_owned(),
            },
            catalog: Prices::default(),
            names: BTreeSet::new(),
            aliases: BTreeMap::new(),
        }
    }
}

impl PredictionHost for Fixture {
    type Transport = Transport;
    fn catalog(&self) -> Option<&dyn ModelCatalog> {
        if matches!(self.mode, Mode::NoRouter) {
            None
        } else {
            Some(self)
        }
    }
    fn deployment(&self, record: &DeploymentRecord) -> Option<PredictionDeployment<'_>> {
        let info = if record.model_name == "current" || matches!(self.mode, Mode::SameId) {
            &self.current
        } else {
            &self.candidate
        };
        Some(PredictionDeployment::read(&self.params, info))
    }
    fn access_context(&self) -> ModelAccessContext<'_> {
        ModelAccessContext {
            view: None,
            global_model_aliases: &self.aliases,
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: 10,
        }
    }
    fn access_dependencies(&self) -> ResolvedDeps<'_> {
        ResolvedDeps {
            teams: None,
            projects: None,
            admission: None,
            now: 1_700_000_000.0_f64,
        }
    }
    fn transforms(&self) -> Vec<LoggerTransforms<'_>> {
        if matches!(self.mode, Mode::Transform) {
            vec![LoggerTransforms {
                kind: CallbackKind::Custom,
                overridden_hooks: &[RequestHook::Call],
            }]
        } else {
            Vec::new()
        }
    }
    fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.names,
            custom_providers: &self.names,
            environment: &self.aliases,
            registry: JSONProviderRegistry::default(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }
    fn services<'services>(
        &'services self,
        resolution: &'services ResolutionContext<'services>,
    ) -> PredictionServices<'services> {
        PredictionServices {
            settings: &self.settings,
            resolution,
            cache: self,
            cost: self,
            minimum: self,
            billing_time: DateTime::UNIX_EPOCH,
        }
    }
    fn counter(&self) -> &AnthropicCountTokensHandler<Transport> {
        &self.counter
    }
    fn limiter(&self) -> Option<&dyn Capacity> {
        if matches!(self.mode, Mode::NoLimiter) {
            None
        } else {
            Some(&self.limiter)
        }
    }
}

pub fn routes(mode: Mode) -> Router {
    router(
        Arc::new(Fixture::from(mode)),
        Arc::new(RequestsState {
            database: None,
            pricing: Fixture::default(),
            timezones: TimeZoneDatabase::none(),
        }),
    )
}
