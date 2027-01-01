mod responses;
mod search;
mod search_walk;
mod tests;
pub mod vector;

use self::responses::ResponsesAdapter;
use self::search::SearchAdapter;
use super::batch_retrieve::ModelListAdapter;
use super::chains::chain_json;
use super::fallbacks::GenericFallbacksAdapter;
use super::support::text_of;
use crate::completion_ports::fallbacks::{FallbacksAdapter, FallbacksConfig};
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::response_id_codecs::container::decode_container_id;
use betterlite_models::decisions::Json;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_retrieve::ModelDeploymentList as _;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_call_types::ports::{
    Answer, Assistants, Container, EmbeddingFactory, Executor, Moderation,
};
use betterlite_sdk::router_completion::types::{Deployment, Picked, Selection};
use betterlite_sdk::router_completion::{RouterCompletionParts, RouterSettings};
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
    let executors = GenericExecutors::new(entries)?;
    let settings = &parts.completion.settings;
    Ok(Arc::new(RouterCallTypes {
        moderation: Arc::new(ModerationAdapter {
            source: Arc::clone(&source),
            parts: Arc::clone(&parts.completion.parts),
        }),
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

struct ModerationAdapter {
    source: Arc<dyn RouterSource>,
    parts: Arc<RouterCompletionParts>,
}

// authorize_member_auto_router_inference reads the actor off the kwargs' metadata bucket, the only copy of the caller a moderation call lends
fn metadata_actor(request: &RequestMap) -> Option<UserAPIKeyAuth> {
    let bucket = if request.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    };
    let Some(Json::Object(fields)) = request.get(bucket) else {
        return None;
    };
    let Some(actor @ Json::Object(_)) = fields.get("user_api_key_auth") else {
        return None;
    };
    let text = serde_json::to_string(actor).ok()?;
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(&text).ok()?)).ok()
}

// the caller lends select the request it later hands update, so the pick's model_info carries the hook's writes in between
const REQUEST_WRITES: &str = "_pre_routing_request_writes";
const EDITS: &str = "edits";
const REMOVED: &str = "removed";
#[async_trait]
impl Moderation for ModerationAdapter {
    fn before(&self, model: &str, request: &mut RequestMap) -> Result<(), GenericError> {
        self.parts
            .fallbacks
            .update(model, request)
            .map_err(|error| GenericError::from(error.class))
    }
    fn known(&self, model: &str) -> Result<bool, GenericError> {
        let list = ModelListAdapter {
            source: Arc::clone(&self.source),
        };
        list.model_list(Some(model))
            .map(|rows| !rows.is_empty())
            .map_err(|error| GenericError::from(error.0.class))
    }
    // _pass_through_moderation_endpoint_factory lends kwargs to async_get_available_deployment, so the hook's writes reach the call
    async fn select(&self, model: &str, request: &RequestMap) -> Result<Deployment, GenericError> {
        // the factory hands async_get_available_deployment no input, so the moderation text never makes a responses call
        let mut lent = request.clone();
        lent.shift_remove("input");
        let actor = metadata_actor(request);
        let selection = Selection(model, &Json::Null, None, &lent, actor.as_ref(), None);
        let picked = self
            .parts
            .routing
            .select_editing(&selection)
            .await
            .map_err(|error| GenericError::from(error.class))?;
        let removed = picked.removed.into_iter().map(Json::Text).collect();
        let writes = RequestMap::from([
            (String::from(EDITS), Json::Object(picked.edits)),
            (String::from(REMOVED), Json::List(removed)),
        ]);
        let mut deployment = picked.deployment;
        deployment
            .model_info
            .insert(String::from(REQUEST_WRITES), Json::Object(writes));
        Ok(deployment)
    }
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
    ) -> Result<(), GenericError> {
        let mut picked = Picked {
            deployment: deployment.clone(),
            edits: RequestMap::new(),
            removed: Vec::new(),
        };
        let writes = picked.deployment.model_info.shift_remove(REQUEST_WRITES);
        if let Some(Json::Object(mut carried)) = writes {
            if let Some(Json::Object(edits)) = carried.shift_remove(EDITS) {
                picked.edits = edits;
            }
            if let Some(Json::List(keys)) = carried.shift_remove(REMOVED) {
                picked.removed = keys
                    .into_iter()
                    .filter_map(|key| {
                        if let Json::Text(name) = key {
                            Some(name)
                        } else {
                            None
                        }
                    })
                    .collect();
            }
        }
        let selected = picked.apply(request, &mut Json::Null);
        self.parts
            .clients
            .update(&selected, request)
            .map_err(|error| GenericError::from(error.class))
    }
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
