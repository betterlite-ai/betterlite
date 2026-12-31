pub mod adapters;

mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::ConfigValue;

use self::adapters::{Answered, AnsweredProcessor, RouterCatalog, SecretEnvironment};
use super::deps::{PassThroughState, RequestRoutes};
use crate::app::pass_through::ports::BedrockCountTokens;
use crate::bedrock_comprehend_routes::ports::{CallerFilterSettings, SystemClock};
use crate::bedrock_comprehend_routes::{BedrockComprehendDeps, router};
use crate::state::ServerState;

const AGENT_RUNTIME_SETTING: &str = "disable_bedrock_agent_runtime_passthrough";

// B3621's one router, inside the auth layers the app puts around every family
pub fn mount(router_in: Router, ps: &PassThroughState) -> Router {
    router_in.merge(router(Arc::new(bedrock_deps(ps))))
}

fn bedrock_deps(ps: &PassThroughState) -> BedrockComprehendDeps<Answered> {
    let server = &ps.routes.server;
    let shared = &server.shared;
    BedrockComprehendDeps {
        processor: Arc::new(AnsweredProcessor {
            processor: Arc::clone(&ps.pipeline.processor),
        }),
        router: Some(Arc::new(RouterCatalog {
            views: Arc::clone(&shared.router_views),
        })),
        tokens: Arc::<BedrockCountTokens>::clone(&ps.ports.count_tokens),
        routes: Arc::<RequestRoutes>::clone(&ps.routes),
        credentials: Arc::new(shared.aws_credentials.clone()),
        // run_aws_signing's one bounded pool, shared by both signing routes of this mount
        signing: Arc::new(AwsSigningExecutor::default()),
        clock: Arc::new(SystemClock),
        environment: Arc::new(SecretEnvironment {
            secrets: Arc::clone(&ps.secrets),
            environment: Arc::clone(&ps.environment),
        }),
        general_settings: agent_runtime_settings(&ps.config),
        filters: caller_filters(server),
    }
}

// the one general_settings key the routes read, as the loaded document holds it
fn agent_runtime_settings(config: &Config) -> BTreeMap<String, JsonValue> {
    let value = match config.document.general_settings.get(AGENT_RUNTIME_SETTING) {
        Some(ConfigValue::Bool(flag)) => JsonValue::Bool(*flag),
        Some(ConfigValue::Text(text)) => JsonValue::String(text.clone()),
        // agent_runtime_disabled reads only a bool or a string, so any other shape leaves the route open
        Some(
            ConfigValue::Null
            | ConfigValue::Number(_)
            | ConfigValue::List(_)
            | ConfigValue::Object(_),
        )
        | None => return BTreeMap::new(),
    };
    BTreeMap::from([(AGENT_RUNTIME_SETTING.to_owned(), value)])
}

// what _caller_headers_without_litellm_secrets drops: the master key, the operator's key header names and the authenticated secrets
fn caller_filters(server: &ServerState) -> CallerFilterSettings {
    let headers = &server.config.sections.auth_headers;
    let endpoint_headers = headers
        .pass_through_endpoints
        .iter()
        .flatten()
        .filter_map(|endpoint| endpoint.headers.as_ref())
        .map(|declared| {
            declared
                .iter()
                .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
                .collect::<JsonObject>()
        })
        .collect();
    CallerFilterSettings {
        master_key: server.config.general_settings.master_key.clone(),
        auth_mode: server.auth_backend_dispatch.settings.flags,
        custom_auth_configured: server.virtual_key_auth.custom.is_some(),
        litellm_key_header_name: headers.custom_key_header_name.clone(),
        endpoint_headers,
    }
}
