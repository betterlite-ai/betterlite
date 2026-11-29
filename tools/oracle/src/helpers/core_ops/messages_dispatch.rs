use betterlite_core::api::messages_dispatch::project::{
    native_request, resolved_provider, route_context,
};
use betterlite_core::api::messages_dispatch::records::{
    MessagesDispatchInput, MessagesPublicRequest,
};
use betterlite_core::api::messages_reasoning_route::seams::{
    ProviderLookup, ProviderResolution, ResolvedTarget,
};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::{Value as SerdeValue, json};

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match native_request(&input.call) {
            Ok(request) => Ok(view(
                &request,
                &Resolution(input.resolution.provider.clone()),
            )),
            Err(error) => Ok(json!({"refusal": error.to_string()})),
        }
    }
}

// The production input plus the scripted get_llm_provider answer: the projection's only dependency.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    call: MessagesDispatchInput,
    resolution: ScriptedResolution,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedResolution {
    provider: Option<String>,
}

struct Resolution(Option<String>);

impl ProviderResolution for Resolution {
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        let provider = self.0.as_ref()?;
        Some(ResolvedTarget {
            model: lookup.model.unwrap_or_default().to_owned(),
            provider: provider.clone(),
            api_base: None,
        })
    }
}

// The projected request and _context's route context, or _native_request's refusal.
fn view(request: &MessagesPublicRequest, resolution: &Resolution) -> SerdeValue {
    let context = route_context(&request.model, resolved_provider(request, resolution));
    json!({
        "request": {
            "model": request.model,
            "messages": request.messages,
            "max_tokens": request.max_tokens,
            "stream": request.stream,
            "api_base": request.api_base,
            "custom_llm_provider": request.custom_llm_provider,
            "kwargs": request.kwargs,
        },
        "context": {
            "route": context.route,
            "provider": context.provider,
            "model": context.model,
        },
    })
}
