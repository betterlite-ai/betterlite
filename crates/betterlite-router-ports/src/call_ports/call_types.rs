mod moderation;
mod responses;
mod search;
mod search_walk;
mod tests;
pub mod vector;

use self::moderation::ModerationAdapter;
use self::responses::ResponsesAdapter;
use self::search::SearchAdapter;
use super::chains::chain_json;
use super::fallbacks::GenericFallbacksAdapter;
use super::support::text_of;
use crate::completion_ports::fallbacks::{FallbacksAdapter, FallbacksConfig};
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_core::api::response_id_codecs::container::decode_container_id;
use betterlite_models::decisions::Json;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_call_types::ports::{
    Answer, Assistants, Container, EmbeddingFactory, Executor,
};
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};
use std::sync::Arc;

pub struct Owners {
    pub fallbacks: Arc<FallbacksConfig>,
    pub assistants: Arc<dyn Assistants>,
    pub embeddings: Arc<dyn EmbeddingFactory>,
}

// Search and mid-stream recovery choose their own chains outside the generic call's initial walk.
fn active_chains(applied: &AppliedSettings, startup: &RouterSettings) -> (Json, Json) {
    let ordinary = applied.fallbacks.as_deref();
    let window = applied.context_window_fallbacks.as_deref();
    (
        ordinary.map_or_else(|| startup.fallbacks.clone(), chain_json),
        window.map_or_else(|| startup.context_window_fallbacks.clone(), chain_json),
    )
}

pub fn call_types(
    source: Arc<dyn RouterSource>,
    generic: Arc<RouterGeneric>,
    parts: &RouterGenericParts,
    entries: Vec<(String, Executor)>,
    owners: Owners,
) -> Result<Arc<RouterCallTypes>, DuplicateCallType> {
    let moderation = Arc::new(ModerationAdapter {
        source: Arc::clone(&source),
        parts: Arc::clone(&parts.completion.parts),
        deferred: parts.completion.parts.routing.has_pre_routing(),
    });
    let executors = moderation.executors(entries)?;
    let settings = &parts.completion.settings;
    Ok(Arc::new(RouterCallTypes {
        moderation,
        responses: Arc::new(ResponsesAdapter {
            source: Arc::clone(&source),
            generic: Arc::clone(&generic),
            settings: Arc::clone(settings),
            fallbacks: Arc::new(GenericFallbacksAdapter {
                source: Arc::clone(&source),
                config: Arc::clone(&owners.fallbacks),
            }),
        }),
        search: Arc::new(SearchAdapter {
            walk: FallbacksAdapter {
                source: Arc::clone(&source),
                config: owners.fallbacks,
            },
            settings: Arc::clone(settings),
        }),
        container: Arc::new(ContainerAdapter {
            source,
            generic: Arc::clone(&generic),
        }),
        generic,
        executors,
        assistants: owners.assistants,
        embeddings: owners.embeddings,
    }))
}

struct ContainerAdapter {
    source: Arc<dyn RouterSource>,
    generic: Arc<RouterGeneric>,
}

// B903 decodes the managed id before a registered container executor sees the native id.
fn container_model(args: &mut RequestMap) -> Option<String> {
    let id = text_of(args, "container_id")?;
    let decoded = decode_container_id(id);
    if let Some(raw) = decoded.response_id {
        args.insert("container_id".to_owned(), Json::Text(raw));
    }
    if let Some(provider) = decoded
        .custom_llm_provider
        .flatten()
        .filter(|name| !name.is_empty())
        && text_of(args, "custom_llm_provider") == Some("openai")
    {
        args.insert("custom_llm_provider".to_owned(), Json::Text(provider));
    }
    decoded
        .model_id
        .flatten()
        .filter(|model| !model.is_empty())
        .or_else(|| {
            text_of(args, "model_id")
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
        })
}

#[async_trait]
impl Container for ContainerAdapter {
    async fn container(&self, mut request: GenericRequest, executor: Executor) -> Answer {
        let _router = self.source.current()?;
        let args = &mut request.args;
        let managed = container_model(args);
        let passthrough = managed.is_none();
        if passthrough && text_of(args, "model").is_none_or(|model| model.trim().is_empty()) {
            return executor.call(request).await;
        }
        if let Some(model) = managed {
            args.insert("model".to_owned(), Json::Text(model));
        }
        args.insert(
            "passthrough_on_no_deployment".to_owned(),
            Json::Bool(passthrough),
        );
        self.generic
            .generic_call_with_fallbacks(executor, None, request)
            .await
    }
}
