mod tests;

use super::{ChatMessage, DropParams, Json, Object, RequestMap, TextSession, as_text};
use betterlite_models::model_capability_predicates::CapabilityRequest as Query;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::openai_base_config::{ModelFamily, model_family};
use betterlite_openai::reasoning_models::{
    ProviderResolution, ReasoningCapabilities, ReasoningError, ResolvedModel, audio,
    catalogue_declares_default, gpt_5, o_series,
};
use std::future::ready;

struct Flags<'catalog>(&'catalog ModelCostMap, RequestMap);

impl ReasoningCapabilities for Flags<'_> {
    fn supports_factory(&mut self, _: &Query<'_>, key: &str) -> impl Future<Output = bool> + Send {
        ready(self.1.get(key) == Some(&Json::Bool(true)))
    }
    fn declared_value_factory(
        &mut self,
        _: &Query<'_>,
        key: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(self.1.get(key).and_then(as_text).map(str::to_owned))
    }
    fn is_explicitly_disabled_factory(
        &mut self,
        _: &Query<'_>,
        key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(self.1.get(key) == Some(&Json::Bool(false)))
    }
    async fn supports_response_schema(&mut self, request: &Query<'_>) -> bool {
        self.supports_factory(request, "supports_response_schema")
            .await
    }
    fn catalogue_declares_default(&mut self) -> bool {
        catalogue_declares_default(self.0.entries.values().map(|row| row.get()))
    }
}

struct OpenAi;
impl ProviderResolution for OpenAi {
    fn resolve_provider(&mut self, model: &str) -> Option<ResolvedModel> {
        Some(ResolvedModel {
            model: model.to_owned(),
            provider: "openai".to_owned(),
        })
    }
}

pub(super) async fn map(
    session: &TextSession,
    model: &str,
    drop_params: DropParams,
    params: (&mut Object, &mut Object),
    messages: &mut Vec<ChatMessage>,
) -> Result<(), ReasoningError> {
    let (non_default_params, optional_params) = params;
    let catalog = &session.capabilities;
    let costs = &session.model_cost.load().cost_map;
    let row = costs.entries.get(model);
    let fields = row.and_then(|value| serde_json::from_str(value.get()).ok());
    let mut flags = Flags(costs, fields.unwrap_or_default());
    match model_family(model, catalog) {
        ModelFamily::OSeries => {
            *messages = o_series::transform_messages(&mut flags, model, messages).await;
            let mut mapping = o_series::Mapping {
                model,
                non_default_params,
                optional_params,
                drop_params,
                catalog,
            };
            o_series::map_params(&mut flags, &mut OpenAi, &mut mapping).await
        }
        ModelFamily::GptReasoning => {
            let mut mapping = gpt_5::Mapping {
                model,
                non_default_params,
                optional_params,
                drop_params,
                catalog,
            };
            gpt_5::map_params(&mut flags, &mut mapping).await
        }
        ModelFamily::Audio | ModelFamily::Gpt | ModelFamily::Unknown => {
            // The audio mapper delegates to the same OpenAI config as ordinary GPT.
            audio::map_params(model, non_default_params, optional_params, catalog);
            Ok(())
        }
    }
}
