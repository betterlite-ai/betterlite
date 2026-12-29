mod tests;

use super::{DropParams, Json, Object, RequestMap, TextSession, as_text};
use betterlite_models::model_capability_predicates::CapabilityRequest as Query;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::openai_base_config::{ModelFamily, model_family};
use betterlite_openai::reasoning_models::{
    ProviderResolution, ReasoningCapabilities, ReasoningError, ResolvedModel, audio,
    catalogue_declares_default, gpt_5, o_series,
};
struct Flags<'catalog>(&'catalog ModelCostMap, RequestMap);

impl ReasoningCapabilities for Flags<'_> {
    async fn supports_factory(&mut self, _: &Query<'_>, key: &str) -> bool {
        self.1.get(key) == Some(&Json::Bool(true))
    }
    async fn declared_value_factory(&mut self, _: &Query<'_>, key: &str) -> Option<String> {
        self.1.get(key).and_then(as_text).map(str::to_owned)
    }
    async fn is_explicitly_disabled_factory(&mut self, _: &Query<'_>, key: &str) -> bool {
        self.1.get(key) == Some(&Json::Bool(false))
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
    non_default_params: &mut Object,
    optional_params: &mut Object,
) -> Result<(), ReasoningError> {
    let catalog = &session.capabilities;
    let costs = &session.model_cost.load().cost_map;
    let fields = costs
        .entries
        .get(model)
        .and_then(|row| serde_json::from_str(row.get()).ok())
        .unwrap_or_default();
    let mut flags = Flags(costs, fields);
    match model_family(model, catalog) {
        ModelFamily::OSeries => {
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
