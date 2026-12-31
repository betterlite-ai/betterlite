use std::sync::Arc;

use betterlite_core::api::messages_native_execute::{
    dispatch::MessagesDispatchRequest,
    entry::{MessagesEntryRequest as Input, MessagesEntryResult as Answer},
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
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use serde_json::Number;

use super::{SdkHooks, messages::status_class};
use crate::app::inference::google_sdk_call::converted;
use crate::state::ServerState;
use betterlite_sdk::call_wrapper::error::plain_error;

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
    args: &mut RequestMap,
) -> Result<Option<Answer>, GenericError> {
    let agent = matches!(args.get("model"), Some(Json::Text(model)) if model.starts_with("a2a/"));
    if !agent && hooks.pre_request.is_empty() && hooks.search.is_empty() {
        return Ok(None);
    }
    let tokens = state.config.litellm_settings.default_max_tokens;
    let request = entry_request(args.clone(), tokens)?;
    let ports = Routed(state);
    let seams = MessagesEntrySeams {
        cache: &ports,
        provider_resolution: &ports,
        pre_request_hooks: &hooks.pre_request,
        search_short_circuits: &hooks.search,
        interceptors: &[],
        redactor: Arc::clone(&state.redactor),
    };
    let dispatch = match execute(request, &seams).await.map_err(entry_error)? {
        MessagesEntryOutcome::Dispatch(next) => next.dispatch,
        MessagesEntryOutcome::Returned(answer) => return Ok(Some(answer)),
    };
    project(args, dispatch);
    Ok(None)
}
fn entry_request(mut args: RequestMap, default_tokens: i64) -> Result<Input, GenericError> {
    args.shift_remove("client");
    Ok(Input {
        max_tokens: converted::<_, Option<i64>>(args.shift_remove("max_tokens"))?
            .unwrap_or(default_tokens),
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
        api_key: converted(args.shift_remove("api_key"))?,
        api_base: converted(args.shift_remove("api_base"))?,
        custom_llm_provider: converted(args.shift_remove("custom_llm_provider"))?,
        client: None,
        kwargs: args,
    })
}
fn project(args: &mut RequestMap, sent: MessagesDispatchRequest) {
    args.retain(|name, _| matches!(name.as_str(), "model" | "api_key" | "api_base"));
    args.extend(sent.kwargs);
    args.shift_remove("is_async");
    args.insert("messages".to_owned(), Json::List(sent.messages));
    let tokens = Json::Number(Number::from(sent.max_tokens));
    args.insert("max_tokens".to_owned(), tokens);
    let provider = sent.custom_llm_provider.map(Json::Text);
    for (name, value) in [
        ("metadata", sent.metadata),
        ("stop_sequences", sent.stop_sequences),
        ("system", sent.system),
        ("temperature", sent.temperature),
        ("thinking", sent.thinking),
        ("tool_choice", sent.tool_choice),
        ("tools", sent.tools.map(Json::List)),
        ("stream", sent.stream.map(Json::Bool)),
        ("top_k", sent.top_k),
        ("top_p", sent.top_p),
        ("custom_llm_provider", provider),
    ] {
        if let Some(item) = value {
            args.insert(name.to_owned(), item);
        }
    }
}
fn entry_error(error: MessagesExecuteError) -> GenericError {
    let class = if let MessagesExecuteError::Raised(value) = &error {
        value
            .status
            .and_then(|status| status_class(status, &value.message))
            .unwrap_or_else(|| plain_error(&value.message))
    } else if let MessagesExecuteError::Classified(value) = &error {
        value.as_ref().clone()
    } else {
        plain_error(&error.to_string())
    };
    GenericError::from(FailureCause::Messages {
        class,
        error: Arc::new(error),
    })
}
