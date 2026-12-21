use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans;
use betterlite_config::sections::weighted_failover;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_queries::messages::{MessagesRequest, RouterFallbacks};
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::RefusalResponse;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::native_stream_fallback::NativeStreamFallback;
use betterlite_router::native_stream_fallback::ports::{Arguments, WrapperState};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream};
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_sdk::router_generic::ports::{GenericAttempt, MessagesAttempt};
use tokio::sync::Mutex;

use super::chains::{
    ProviderTables, attempted_from, chain_json, override_chain, refusal_available,
};
use super::messages_stream::{LivePrimary, MessagesLauncher, NativeMessagesStream};
use super::support::{enabled_flag, object_of, text_of};
use super::timeouts::is_truthy;
use crate::completion_ports::fallbacks::FallbacksConfig;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

const CONTROLS_KEY: &str = "_mid_stream_fallback_controls";

pub struct MessagesConfig {
    pub fallbacks: Arc<FallbacksConfig>,
    pub plans: fallback_plans::Settings,
    pub weighted_failover: weighted_failover::Settings,
}

pub struct MessagesAttemptAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<MessagesConfig>,
}

fn prepare_hop(request: &RequestMap) -> RequestMap {
    let mut hop = request.clone();
    let controls = match hop.shift_remove(CONTROLS_KEY) {
        Some(Json::Object(fields)) => fields,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            JsonObject::new()
        }
    };
    for (key, value) in &controls {
        hop.insert(key.clone(), value.clone());
    }
    hop.insert(String::from(CONTROLS_KEY), Json::Object(controls));
    hop
}

fn target_order_of(request: &RequestMap) -> Option<i64> {
    request.get("_target_order").and_then(|value| match value {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    })
}

fn can_fall_back(
    router: &ProxyRouter,
    config: &MessagesConfig,
    model_group: &str,
    request: &RequestMap,
) -> bool {
    let snapshot = router.catalog_snapshot();
    let tables = ProviderTables::build(&snapshot);
    let names = tables.provider_names();
    let top = object_of(request, "metadata");
    let team_id = text_of(&top, "user_api_key_team_id");
    let fallbacks = override_chain(request, "fallbacks");
    let policy = override_chain(request, "content_policy_fallbacks");
    let attempted = attempted_from(request, model_group);
    let empty = AttemptedTargets::default();
    let attempted_keys = attempted.as_ref().unwrap_or(&empty);
    let metadata = request_metadata(request);
    let query = MessagesRequest {
        metadata: &metadata,
        team_id,
        target_order: target_order_of(request),
        fallbacks: fallbacks.as_deref(),
        content_policy_fallbacks: policy.as_deref(),
        disable_fallbacks: enabled_flag(request, "disable_fallbacks"),
        attempted_targets: attempted_keys,
    };
    let router_fallbacks = RouterFallbacks {
        settings: &config.plans,
        weighted_failover: config.weighted_failover,
        provider_names: names,
    };
    router
        .catalog_queries(&snapshot)
        .messages_can_fall_back(model_group, &query, &router_fallbacks)
        .unwrap_or(true)
}

fn fallback_arguments(
    router: &ProxyRouter,
    config: &MessagesConfig,
    model_group: String,
    hop_kwargs: RequestMap,
) -> Arguments {
    let snapshot = router.catalog_snapshot();
    let tables = ProviderTables::build(&snapshot);
    let names = tables.provider_names();
    let refused = refusal_available(
        &hop_kwargs,
        &model_group,
        &config.plans,
        &names,
        RefusalResponse::RefusalWithStopDetails,
        "anthropic_messages",
    );
    let can = can_fall_back(router, config, &model_group, &hop_kwargs);
    Arguments {
        model_group,
        kwargs: hop_kwargs,
        aliases: router.aliases.clone(),
        fallbacks: chain_json(&config.plans.fallbacks),
        context_window_fallbacks: chain_json(&config.plans.context_window_fallbacks),
        content_policy_fallbacks: chain_json(&config.plans.content_policy_fallbacks),
        can_fall_back: can,
        refusal_fallback_available: refused,
    }
}

#[async_trait]
impl MessagesAttempt for MessagesAttemptAdapter {
    async fn attempt(
        &self,
        request: RequestMap,
        plain: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let router = self
            .source
            .current()
            .map_err(|error| GenericError::from(RouterError::from(error).class))?;
        let stream_requested = is_truthy(request.get("stream"));
        let model_group = text_of(&request, "model").unwrap_or_default().to_owned();
        let hop_kwargs = prepare_hop(&request);
        let outcome = plain.call(request).await?;
        let stream = match outcome {
            GenericOutcome::Stream(stream) => stream,
            other @ (GenericOutcome::Json(_)
            | GenericOutcome::Bytes(_)
            | GenericOutcome::Http(_)) => return Ok(other),
        };
        if !stream_requested {
            return Ok(GenericOutcome::Stream(stream));
        }
        let arguments = fallback_arguments(&router, &self.config, model_group, hop_kwargs);
        let hidden = stream.hidden_params();
        let primary: Arc<Mutex<Box<dyn GenericStream>>> = Arc::new(Mutex::new(stream));
        let inner = NativeStreamFallback::new(
            Box::new(LivePrimary {
                stream: Arc::clone(&primary),
            }),
            Box::new(MessagesLauncher {
                source: Arc::clone(&self.source),
                config: Arc::clone(&self.config),
                plain,
            }),
            WrapperState {
                hidden_params: hidden,
            },
            arguments,
        );
        Ok(GenericOutcome::Stream(Box::new(NativeMessagesStream {
            inner,
            primary,
        })))
    }
}
