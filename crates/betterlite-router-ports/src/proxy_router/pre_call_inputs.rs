use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::chat::ChatMessage;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::context_placement::error::PlacementError;
use betterlite_router::context_placement::request::RequestCounter;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::router_info::{
    SuppliedDeployment, get_router_model_info,
};
use betterlite_router::router_predicates::params::{ParamSupport, ResolvedProvider};
use betterlite_router::static_eligibility::tokens::{TokenCountError, TokenCounter, TokenLimits};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{Message, TextInput, TokenRequest};
use futures_util::FutureExt as _;

use super::model_info::InstalledRouter;
use crate::router_source::RouterSource;

mod tests;

// B323's and B364's view of the router's provider parameters, read through the live router on every call.
pub struct RouterParams {
    pub source: Arc<dyn RouterSource>,
}

impl ParamSupport for RouterParams {
    fn is_authenticating_provider(&self, model: &str, custom_llm_provider: Option<&str>) -> bool {
        if self.source.current().is_err() {
            return false;
        }
        authenticating_provider(Some(model), custom_llm_provider).is_some()
    }

    fn resolve_provider(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<ResolvedProvider> {
        let router = self.source.current().ok()?;
        let loaded = router.lookup.model_cost.load();
        let resolution = router.lookup.resolution(&loaded);
        let request = ResolutionRequest {
            model,
            custom_llm_provider,
            api_base: None,
            api_key: None,
        };
        let resolved = resolve(&request, &resolution).ok()?;
        Some(ResolvedProvider {
            model: resolved.model,
            custom_llm_provider: resolved.provider.slug().to_owned(),
        })
    }

    fn supported_openai_params(
        &self,
        model: &str,
        custom_llm_provider: &str,
        base_model: Option<&str>,
    ) -> Option<Vec<String>> {
        let router = self.source.current().ok()?;
        let loaded = router.lookup.model_cost.load();
        let resolution = router.lookup.resolution(&loaded);
        let parameters = ChatParams {
            resolution: &resolution,
            cost_map: &router.cost_map_snapshot(),
        };
        parameters.supported(model, Some(custom_llm_provider), base_model)
    }
}

// The context-window filter's view of the router's deployment metadata, read through the live router on every call.
pub struct RouterTokenLimits {
    pub source: Arc<dyn RouterSource>,
}

impl TokenLimits for RouterTokenLimits {
    fn max_input_tokens(&self, spec: &DeploymentSpec, model: &str) -> Option<usize> {
        let router = self.source.current().ok()?;
        let loaded = router.lookup.model_cost.load();
        let installed = InstalledRouter::new(&router, &loaded);
        let catalog = CatalogSnapshot {
            catalog: &installed.snapshot,
        };
        let deployment = SuppliedDeployment {
            model_info: &spec.model_info,
            litellm_params: Some(&spec.litellm_params),
        };
        let mut keys = ModelCostKeys::default();
        let info = get_router_model_info(
            &installed.metadata(&catalog),
            Some(deployment),
            model,
            None,
            &mut keys,
        )
        .now_or_never()?
        .ok()
        .flatten()?;
        declared_window(&info)
    }
}

// isinstance(max_input_tokens, int) for a non-negative count: only a JSON integer that fits usize
fn declared_window(info: &JsonObject) -> Option<usize> {
    let Some(Json::Number(number)) = info.get("max_input_tokens") else {
        return None;
    };
    let value = number.as_u64()?;
    usize::try_from(value).ok()
}

// The pre-call token count over the same default-model counter litellm.token_counter builds.
pub struct RouterTokenCounter {
    pub counter: Arc<Counter>,
}

#[async_trait]
impl TokenCounter for RouterTokenCounter {
    async fn count_messages(
        &self,
        messages: &[Message],
        tools: &[Json],
    ) -> Result<usize, TokenCountError> {
        let request = TokenRequest {
            model: "",
            custom_tokenizer: None,
            text: None,
            messages: Some(messages),
            count_response_tokens: Some(false),
            tools: (!tools.is_empty()).then_some(tools),
            tool_choice: None,
        };
        Ok(self.counter.count(&request).await?)
    }
}

// _counted_request_tokens: litellm.token_counter over the resolved messages, then over the out-of-band text when there is some
#[async_trait]
impl RequestCounter for RouterTokenCounter {
    async fn count(&self, messages: &[ChatMessage], text: &str) -> Result<u64, PlacementError> {
        let counted = self.request_tokens(messages, text).await;
        counted.map_err(|error| PlacementError::Count {
            message: error.to_string(),
        })
    }
}

impl RouterTokenCounter {
    async fn request_tokens(
        &self,
        messages: &[ChatMessage],
        text: &str,
    ) -> Result<u64, TokenCountError> {
        let mut wire: Vec<Message> = Vec::with_capacity(messages.len());
        for message in messages {
            wire.push(serde_json::from_value(serde_json::to_value(message)?)?);
        }
        let mut counted = self.count_messages(&wire, &[]).await?;
        if !text.is_empty() {
            let input = TextInput::One(text.to_owned());
            let request = TokenRequest {
                model: "",
                custom_tokenizer: None,
                text: Some(&input),
                messages: None,
                count_response_tokens: Some(false),
                tools: None,
                tool_choice: None,
            };
            let out_of_band = self.counter.count(&request).await?;
            counted = counted
                .checked_add(out_of_band)
                .ok_or(CountError::Overflow)?;
        }
        let total = u64::try_from(counted).map_err(|_overflow| CountError::Overflow)?;
        Ok(total)
    }
}
