use std::sync::Arc;

use betterlite_core::api::messages_native_execute::{
    dispatch::MessagesDispatchRequest,
    entry::MessagesEntryRequest,
    error::MessagesExecuteError,
    pipeline::{MessagesEntryOutcome, execute},
    seams::{CacheControlHook, CacheControlOutcome, CacheControlRequest, MessagesEntrySeams},
};
use betterlite_core::api::messages_reasoning_route::seams::{
    ProviderLookup, ProviderResolution, ResolvedTarget,
};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{CatalogTables, ResolutionRequest, resolve};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use secrecy::SecretString;
use serde_json::Number;

use super::{SdkHooks, continuation::entry_error};
use crate::app::inference::google_sdk_call::converted;
use crate::state::ServerState;

struct Routed<'a>(&'a ServerState);

impl ProviderResolution for Routed<'_> {
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        let tables = CatalogTables::new(Arc::clone(&self.0.shared.model_cost));
        let input = ResolutionRequest {
            model: lookup.model?,
            custom_llm_provider: lookup.custom_llm_provider,
            api_base: lookup.api_base,
            api_key: None,
        };
        let target = resolve(&input, &tables.context(&tables.model_cost.load())).ok()?;
        Some(ResolvedTarget {
            model: target.model,
            provider: target.provider.slug().to_owned(),
            api_base: target.api_base,
        })
    }
}

// The routed provider performs cache placement when it receives the prepared arguments.
impl CacheControlHook for Routed<'_> {
    fn maybe_inject_cache_control(
        &self,
        input: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        Ok(CacheControlOutcome {
            messages: input.messages.to_vec(),
            system: input.system.cloned(),
        })
    }
}

pub(super) async fn prepare(
    hooks: &SdkHooks,
    state: &ServerState,
    mut args: RequestMap,
) -> Result<MessagesEntryOutcome, GenericError> {
    args.shift_remove("client");
    let request = MessagesEntryRequest {
        max_tokens: converted::<_, Option<i64>>(args.shift_remove("max_tokens"))?
            .unwrap_or(state.config.litellm_settings.default_max_tokens),
        model: converted(args.shift_remove("model"))?,
        messages: converted(args.shift_remove("messages"))?,
        stream: converted(args.shift_remove("stream"))?,
        tools: converted(args.shift_remove("tools"))?,
        metadata: args.shift_remove("metadata"),
        stop_sequences: args.shift_remove("stop_sequences"),
        system: args.shift_remove("system"),
        temperature: args.shift_remove("temperature"),
        thinking: args.shift_remove("thinking"),
        tool_choice: args.shift_remove("tool_choice"),
        top_k: args.shift_remove("top_k"),
        top_p: args.shift_remove("top_p"),
        api_key: converted::<_, Option<String>>(args.shift_remove("api_key"))?
            .map(SecretString::from),
        api_base: converted(args.shift_remove("api_base"))?,
        custom_llm_provider: converted(args.shift_remove("custom_llm_provider"))?,
        client: None,
        kwargs: args,
    };
    let ports = Routed(state);
    let seams = MessagesEntrySeams {
        cache: &ports,
        provider_resolution: &ports,
        pre_request_hooks: &hooks.pre_request,
        search_short_circuits: &hooks.search,
        interceptors: &[],
        redactor: Arc::clone(&state.redactor),
    };
    execute(request, &seams).await.map_err(entry_error)
}

pub(super) fn project(args: &mut RequestMap, dispatch: MessagesDispatchRequest) {
    args.retain(|name, _| matches!(name.as_str(), "model" | "api_key" | "api_base"));
    args.extend(dispatch.kwargs);
    args.shift_remove("is_async");
    args.insert("messages".to_owned(), Json::List(dispatch.messages));
    args.insert(
        "max_tokens".to_owned(),
        Json::Number(Number::from(dispatch.max_tokens)),
    );
    for (name, value) in [
        ("metadata", dispatch.metadata),
        ("stop_sequences", dispatch.stop_sequences),
        ("system", dispatch.system),
        ("temperature", dispatch.temperature),
        ("thinking", dispatch.thinking),
        ("tool_choice", dispatch.tool_choice),
        ("tools", dispatch.tools.map(Json::List)),
        ("stream", dispatch.stream.map(Json::Bool)),
        ("top_k", dispatch.top_k),
        ("top_p", dispatch.top_p),
        (
            "custom_llm_provider",
            dispatch.custom_llm_provider.map(Json::Text),
        ),
    ] {
        if let Some(item) = value {
            args.insert(name.to_owned(), item);
        }
    }
}
