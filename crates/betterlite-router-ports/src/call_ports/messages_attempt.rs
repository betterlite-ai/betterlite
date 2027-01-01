use super::chains::{
    ProviderTables, RefusalCall, attempted_from, chain_json, override_chain, refusal_available,
};
use super::messages_stream::{LivePrimary, MessagesLauncher, NativeMessagesStream};
use super::support::{object_of, text_of};
use super::timeouts::is_effective;
use crate::completion_ports::fallbacks::FallbacksConfig;
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_config::sections::{fallback_plans, weighted_failover};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_queries::messages::{MessagesRequest, RouterFallbacks};
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::RefusalResponse::RefusalWithStopDetails;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::native_stream_fallback::NativeStreamFallback;
use betterlite_router::native_stream_fallback::ports::{Arguments, WrapperState};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream, error::GenericError};
use betterlite_sdk::router_generic::ports::{AttemptFailure, GenericAttempt, MessagesAttempt};
use std::sync::Arc;
use tokio::sync::Mutex;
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
fn take_controls(request: &mut RequestMap) -> JsonObject {
    let Some(Json::Object(fields)) = request.shift_remove(CONTROLS_KEY) else {
        return JsonObject::new();
    };
    fields
}
fn build_hop(request: &RequestMap, controls: &JsonObject, model_group: &str) -> RequestMap {
    let mut hop = request.clone();
    hop.extend(controls.clone());
    hop.insert(String::from(CONTROLS_KEY), Json::Object(controls.clone()));
    hop.insert(String::from("model"), Json::Text(model_group.to_owned()));
    hop
}
fn target_order_of(request: &RequestMap) -> Option<i64> {
    let Some(Json::Number(number)) = request.get("_target_order") else {
        return None;
    };
    number.as_i64()
}
fn can_fall_back(
    router: &ProxyRouter,
    indexes: &RouterIndexes,
    config: &MessagesConfig,
    model_group: &str,
    request: &RequestMap,
) -> bool {
    let metadata = request_metadata(request);
    let top = object_of(request, "metadata");
    let fallbacks = override_chain(request, "fallbacks");
    let policy = override_chain(request, "content_policy_fallbacks");
    let attempted = attempted_from(request, model_group);
    let empty = AttemptedTargets::default();
    let query = MessagesRequest {
        metadata: &metadata,
        team_id: text_of(&top, "user_api_key_team_id"),
        target_order: target_order_of(request),
        fallbacks: fallbacks.as_deref(),
        content_policy_fallbacks: policy.as_deref(),
        disable_fallbacks: matches!(request.get("disable_fallbacks"), Some(Json::Bool(true))),
        attempted_targets: attempted.as_ref().unwrap_or(&empty),
    };
    let tables = ProviderTables::new(router);
    let applied = router.applied_settings();
    let router_fallbacks = RouterFallbacks {
        settings: &config.plans,
        weighted_failover: weighted_failover::Settings {
            enabled: applied
                .enable_weighted_failover
                .unwrap_or(config.weighted_failover.enabled),
        },
        provider_names: tables.provider_names(),
    };
    let snapshot = router.catalog_snapshot();
    router
        .catalog_queries(&snapshot, indexes)
        .messages_can_fall_back(model_group, &query, &router_fallbacks)
        .unwrap_or(true)
}
pub(super) fn fallback_arguments(
    router: &ProxyRouter,
    config: &MessagesConfig,
    model_group: String,
    hop: RequestMap,
) -> Arguments {
    let tables = ProviderTables::new(router);
    let names = tables.provider_names();
    let call = RefusalCall("anthropic_messages", RefusalWithStopDetails);
    let refusal = refusal_available(&hop, &model_group, &config.plans, &names, &call);
    let indexes = router.indexes_snapshot();
    let can = can_fall_back(router, &indexes, config, &model_group, &hop);
    Arguments {
        model_group,
        kwargs: hop,
        aliases: indexes.aliases.clone(),
        fallbacks: chain_json(&config.plans.fallbacks),
        context_window_fallbacks: chain_json(&config.plans.context_window_fallbacks),
        content_policy_fallbacks: chain_json(&config.plans.content_policy_fallbacks),
        can_fall_back: can,
        refusal_fallback_available: refusal,
    }
}
impl MessagesAttemptAdapter {
    fn wrap_stream(
        &self,
        arguments: Arguments,
        stream: Box<dyn GenericStream>,
        plain: Arc<dyn GenericAttempt>,
    ) -> GenericOutcome {
        let hidden = stream.hidden_params();
        let primary: Arc<Mutex<Box<dyn GenericStream>>> = Arc::new(Mutex::new(stream));
        let inner = NativeStreamFallback::new(
            Box::new(LivePrimary(Arc::clone(&primary))),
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
        GenericOutcome::Stream(Box::new(NativeMessagesStream { inner, primary }))
    }
}
#[async_trait]
impl MessagesAttempt for MessagesAttemptAdapter {
    async fn attempt(
        &self,
        request: RequestMap,
        plain: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, AttemptFailure> {
        let router = self.source.current().map_err(GenericError::from)?;
        let stream_requested = is_effective(request.get("stream"));
        let model_group = text_of(&request, "model").unwrap_or_default().to_owned();
        let mut plain_request = request;
        let controls = take_controls(&mut plain_request);
        let hop = build_hop(&plain_request, &controls, &model_group);
        let outcome = plain.call_for_retry(plain_request).await?;
        let stream = match outcome {
            GenericOutcome::Stream(stream) => stream,
            other @ (GenericOutcome::Json(_)
            | GenericOutcome::Bytes(_)
            | GenericOutcome::Http(_)) => return Ok(other),
        };
        if !stream_requested {
            return Ok(GenericOutcome::Stream(stream));
        }
        let arguments = fallback_arguments(&router, &self.config, model_group, hop);
        Ok(self.wrap_stream(arguments, stream, plain))
    }
}
